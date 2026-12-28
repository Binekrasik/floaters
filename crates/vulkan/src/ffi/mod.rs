//! Vulkan and Linux FFI boundary. Only this module touches driver handles or raw memory.
//!
//! Device, image, and submission owners keep resources alive across queued GPU access.
//! Engine excludes queue submissions while its owned presentation worker is active.
//! Shutdown waits for completion; ordinary GPU and swapchain retirement only polls.
#![allow(
    unsafe_code,
    reason = "Vulkan and DMA-BUF FFI are isolated behind owned, validated resources"
)]
mod adaptive;
mod barrier;
mod blur;
mod compose;
mod device;
mod dma_sync;
mod draw;
mod flight;
mod formats;
mod image;
mod pipelines;
mod priority;
mod readback;
#[cfg(test)]
mod tests;
mod upload;
mod wsi;

use device::{Device, create_device};
pub use dma_sync::pending_writes;
use flight::{Flight, SubmitScratch};
use formats::{DmaFormat, query_formats};
pub(super) use image::{HostBuffer, Image, with_host_bytes};
use pipelines::{Pipelines, create_pipelines};

use crate::{Composition, Error, GpuPriority, PresentationWindow, SubmissionTiming};
use smithay::backend::renderer::{TextureFilter, sync::SyncPoint};
use std::{
    os::fd::OwnedFd,
    path::Path,
    rc::{Rc, Weak},
};

const WAIT_NS: u64 = 5_000_000_000;

/// A rectangle `[x0, y0, x1, y1)` in target pixels with `ThornyUI`'s corners of `radius`
/// pixels, which the shaders clamp to half the shorter side.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct RoundedMask {
    pub(super) bounds: [f32; 4],
    pub(super) radius: f32,
}

/// Inline-optimized list of `[x, y, w, h]` target rectangles so typical quads (1-4 rects)
/// allocate zero heap memory per frame.
#[derive(Debug)]
pub(super) enum RectList {
    Inline { items: [[u32; 4]; 4], len: u8 },
    Heap(Vec<[u32; 4]>),
}
impl RectList {
    pub(super) const fn new() -> Self {
        Self::Inline {
            items: [[0; 4]; 4],
            len: 0,
        }
    }
    pub(super) fn push(&mut self, rect: [u32; 4]) {
        match self {
            Self::Inline { items, len } => {
                let index = usize::from(*len);
                if index < items.len() {
                    items[index] = rect;
                    *len += 1;
                } else {
                    let mut heap = Vec::with_capacity(8);
                    heap.extend_from_slice(items);
                    heap.push(rect);
                    *self = Self::Heap(heap);
                }
            }
            Self::Heap(heap) => heap.push(rect),
        }
    }
    pub(super) fn as_slice(&self) -> &[[u32; 4]] {
        match self {
            Self::Inline { items, len } => &items[..usize::from(*len)],
            Self::Heap(heap) => heap.as_slice(),
        }
    }
    pub(super) fn len(&self) -> usize {
        self.as_slice().len()
    }
    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
impl std::ops::Deref for RectList {
    type Target = [[u32; 4]];
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

#[derive(Debug)]
pub(super) enum Draw {
    Blur {
        scissor: [u32; 4],
        settings: crate::BlurSettings,
        /// Clips the filtered contribution inside `scissor` to a rounded shape.
        mask: Option<RoundedMask>,
        /// Receives the filtered region, premultiplied by the mask's coverage, instead of
        /// the canvas. The image has the size of `scissor`.
        capture: Option<Rc<Image>>,
    },
    Clear {
        color: [f32; 4],
        scissor: [u32; 4],
    },
    Quad {
        image: Option<Rc<Image>>,
        vertices: [[f32; 4]; 4],
        color: [f32; 4],
        scissors: RectList,
        /// `[x, y, w, h]` target rectangles where the source is opaque before `color` applies.
        opaque: RectList,
        filter: TextureFilter,
        /// Clips the quad to a rounded shape; edge pixels blend by their coverage.
        mask: Option<RoundedMask>,
    },
}

const CAPTURE_SLOTS: usize = 8;

pub(super) struct Engine {
    /// Submitted flights of every display lane.
    flights: Vec<Flight>,
    /// Submitted transfer flights on the dedicated capture queue (dropped before `device`).
    capture_flights: Vec<Flight>,
    /// Per lane, completed flights ready for reuse.
    idle: Vec<Vec<Flight>>,
    /// Completed capture transfer flights ready for reuse.
    capture_idle: Vec<Flight>,
    /// Per lane, flights created so far.
    created: Vec<usize>,
    /// Capture transfer flights created so far.
    capture_created: usize,
    /// Flights each lane may create.
    slots: usize,
    /// When set, the next [`Self::draw`] call is background capture work and does not feed
    /// display timings or adaptive lane selection.
    background_next_draw: bool,
    selector: adaptive::Selector,
    /// Per lane, the probe the selector measures inactive lanes with; empty when the
    /// device does not adapt.
    probes: Vec<adaptive::Probe>,
    /// Strong cache of recently imported client DMA-BUF textures, keyed by `WeakDmabuf`.
    /// Entries drop automatically on `retire()` once the client destroys its `wl_buffer`.
    /// Declared before `device` so all cached Vulkan images drop before the Vulkan device.
    dma_cache: Vec<(smithay::backend::allocator::dmabuf::WeakDmabuf, Rc<Image>)>,
    submit_scratch: SubmitScratch,
    failed: bool,
    pipelines: Pipelines,
    device: Rc<Device>,
    images: Vec<Weak<Image>>,
    formats: Vec<DmaFormat>,
    pending_waits: Vec<OwnedFd>,
    window: Option<wsi::WindowState>,
    retired_windows: Vec<wsi::WindowState>,
    acquired: Option<wsi::Acquired>,
    submission_id: u64,
    timings: std::collections::VecDeque<SubmissionTiming>,
    pixel_probe: Option<(u32, u32)>,
    pixel_samples: std::collections::VecDeque<(u64, u32)>,
}
impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("device", &self.device)
            .field("in_flight", &self.flights.len())
            .finish_non_exhaustive()
    }
}
impl Engine {
    pub(super) fn new(
        node: Option<&Path>,
        priority: GpuPriority,
        composition: Composition,
    ) -> Result<Self, Error> {
        Self::create(node, None, priority, composition)
    }
    pub(super) fn new_window(
        window: Rc<dyn PresentationWindow>,
        priority: GpuPriority,
    ) -> Result<Self, Error> {
        Self::create(None, Some(window), priority, Composition::Graphics)
    }
    fn create(
        node: Option<&Path>,
        window: Option<Rc<dyn PresentationWindow>>,
        priority: GpuPriority,
        composition: Composition,
    ) -> Result<Self, Error> {
        let device = create_device(node, window, priority, composition)?;
        let pipelines = create_pipelines(&device)?;
        let formats = if node.is_some() || device.surface.is_some() {
            query_formats(&device)?
        } else {
            Vec::new()
        };
        let lanes = device.lanes.len();
        let mut idle = Vec::with_capacity(lanes);
        let mut created = Vec::with_capacity(lanes);
        for lane in 0..lanes {
            idle.push(vec![
                Flight::new(Rc::clone(&device), lane)?,
                Flight::new(Rc::clone(&device), lane)?,
            ]);
            created.push(2);
        }
        let probes = match &pipelines.probe {
            Some(pipeline) => (0..lanes)
                .map(|lane| adaptive::Probe::new(&device, pipeline, lane))
                .collect::<Result<_, _>>()?,
            None => Vec::new(),
        };
        // Adaptive devices start on the graphics lane, which costs less GPU time when the
        // graphics queue is not saturated.
        let graphics = device.lane_of(Composition::Graphics).unwrap_or(0);
        Ok(Self {
            flights: Vec::new(),
            capture_flights: Vec::new(),
            idle,
            capture_idle: Vec::new(),
            created,
            capture_created: 0,
            slots: 2,
            background_next_draw: false,
            selector: adaptive::Selector::new(if probes.is_empty() { 1 } else { lanes }, graphics),
            probes,
            dma_cache: Vec::new(),
            submit_scratch: SubmitScratch::default(),
            failed: false,
            pipelines,
            device,
            images: Vec::new(),
            formats,
            pending_waits: Vec::new(),
            window: None,
            retired_windows: Vec::new(),
            acquired: None,
            submission_id: 0,
            timings: std::collections::VecDeque::with_capacity(64),
            pixel_probe: None,
            pixel_samples: std::collections::VecDeque::with_capacity(64),
        })
    }
    pub(super) fn presentation_fd(&self) -> Result<Option<OwnedFd>, Error> {
        self.device
            .presenter
            .as_ref()
            .map(wsi::presenter::Presenter::wakeup_fd)
            .transpose()
    }
    pub(super) fn render_device(&self) -> Option<libc::dev_t> {
        self.device.render_node_id
    }
    pub(super) fn device_name(&self) -> &str {
        &self.device.name
    }
    pub(super) fn composition(&self) -> Composition {
        self.device.composition
    }
    pub(super) fn active_composition(&self) -> Composition {
        self.device.lanes[self.selector.active()].composition
    }
    pub(super) fn force_composition(&mut self, composition: Option<Composition>) {
        self.selector
            .force(composition.and_then(|composition| self.device.lane_of(composition)));
    }
    pub(super) fn set_slots(&mut self, slots: usize) {
        self.slots = slots.max(2);
    }
    /// Whether some accepted render target is unreadable for the blur, which then takes a
    /// round trip through a full-size scene image.
    pub(super) fn backdrop_needs_full_damage(&self) -> bool {
        self.device
            .lane_of(Composition::Graphics)
            .is_some_and(|lane| self.pipelines.blur(lane).is_some())
            && (self
                .formats
                .iter()
                .any(|format| format.renderable && !format.readable)
                || (self.device.surface.is_some() && !self.device.window_readable))
    }
    pub(super) fn check_image(&self, image: &Image) -> Result<(), Error> {
        if Rc::ptr_eq(&self.device, &image.device) {
            Ok(())
        } else {
            Err(Error::WrongDevice)
        }
    }
    pub(super) fn set_refresh_interval(&mut self, interval: std::time::Duration) {
        self.selector.set_refresh(interval);
    }
    /// Retires completed submissions and lets an adaptive device switch lanes, so a later
    /// [`Self::has_capacity`] answers for the lane the next frame uses.
    pub(super) fn reap(&mut self) -> Result<(), Error> {
        if self.is_idle() {
            return Ok(());
        }
        self.retire()?;
        self.adapt()
    }
    /// Whether no display flights, capture flights, probes or retired swapchains need polling.
    pub(super) fn is_idle(&self) -> bool {
        self.flights.is_empty()
            && self.capture_flights.is_empty()
            && self.retired_windows.is_empty()
            && self.probes.iter().all(|probe| !probe.is_pending())
    }
    /// Retires completed submissions without changing lanes.
    fn retire(&mut self) -> Result<(), Error> {
        let mut i = 0;
        while i < self.flights.len() {
            if self.flights[i].complete()? {
                let mut finished = self.flights.swap_remove(i);
                if !finished.background
                    && let Some(timing) = finished.timing()?
                {
                    let finish = timing.completion.unwrap_or(timing.readiness);
                    self.selector
                        .observe_frame(finished.lane, finish, finished.work);
                    if self.timings.len() == 64 {
                        self.timings.pop_front();
                    }
                    self.timings.push_back(timing);
                }
                if !finished.background
                    && let Some(sample) = finished.pixel_sample()?
                {
                    if self.pixel_samples.len() == 64 {
                        self.pixel_samples.pop_front();
                    }
                    self.pixel_samples.push_back(sample);
                }
                finished.recycle();
                self.idle[finished.lane].push(finished);
            } else {
                i += 1;
            }
        }
        let mut c = 0;
        while c < self.capture_flights.len() {
            if self.capture_flights[c].complete()? {
                let mut finished = self.capture_flights.swap_remove(c);
                finished.recycle();
                self.capture_idle.push(finished);
            } else {
                c += 1;
            }
        }
        self.images.retain(|image| image.strong_count() > 0);
        self.dma_cache.retain(|(weak, _)| weak.upgrade().is_some());
        if let Err(error) = self.reap_windows() {
            self.failed = true;
            return Err(error);
        }
        Ok(())
    }
    /// Feeds completed probes to the selector and switches lanes when it decides to.
    fn adapt(&mut self) -> Result<(), Error> {
        let active = self.selector.active();
        let pending = self
            .flights
            .iter()
            .filter(|flight| !flight.background && flight.lane == active)
            .filter_map(|flight| flight.submission.map(|(_, submitted)| submitted.elapsed()))
            .max();
        for probe in &mut self.probes {
            let Some((wait, execution)) = probe.poll()? else {
                continue;
            };
            let now = std::time::Instant::now();
            if let Some(lane) =
                self.selector
                    .observe_probe(now, probe.lane(), wait, execution, pending)
            {
                let [compute, graphics] = self
                    .selector
                    .estimates()
                    .map(|estimate| estimate.map(|seconds| (seconds * 1e6).round()));
                tracing::info!(
                    composition = ?self.device.lanes[lane].composition,
                    compute_us = ?compute,
                    graphics_us = ?graphics,
                    pending_us = ?pending.map(|age| age.as_micros()),
                    "adaptive composition switched lanes"
                );
                break;
            }
        }
        Ok(())
    }
    /// Probes the inactive lane when its last probe is older than the probe interval.
    fn probe_inactive_lane(&mut self) -> Result<(), Error> {
        let Some(lane) = self.selector.probe_lane() else {
            return Ok(());
        };
        let Some(probe) = self.probes.get_mut(lane) else {
            return Ok(());
        };
        if probe
            .last
            .is_some_and(|last| last.elapsed() < adaptive::PROBE_INTERVAL)
        {
            return Ok(());
        }
        probe.submit(self.selector.work())
    }
    pub(super) fn has_capacity(&self) -> bool {
        self.available_slots() > 0
    }
    pub(super) fn available_slots(&self) -> usize {
        if self.failed
            || self
                .device
                .presenter
                .as_ref()
                .is_some_and(wsi::presenter::Presenter::busy)
        {
            return 0;
        }
        let lane = self.selector.active();
        self.idle[lane]
            .len()
            .saturating_add(self.slots.saturating_sub(self.created[lane]))
    }
    pub(super) fn available_capture_slots(&self) -> usize {
        if self.failed {
            return 0;
        }
        self.capture_idle
            .len()
            .saturating_add(CAPTURE_SLOTS.saturating_sub(self.capture_created))
    }
    pub(super) fn mark_next_draw_background(&mut self) {
        self.background_next_draw = true;
    }
    pub(super) fn submission_id(&self) -> u64 {
        self.submission_id
    }
    pub(super) fn take_timings(&mut self) -> impl Iterator<Item = SubmissionTiming> + '_ {
        self.timings.drain(..)
    }
    pub(super) fn set_pixel_probe(&mut self, coord: Option<(u32, u32)>) {
        self.pixel_probe = coord;
    }
    pub(super) fn take_pixel_samples(&mut self) -> impl Iterator<Item = (u64, u32)> + '_ {
        self.pixel_samples.drain(..)
    }
    fn flight(&mut self) -> Result<Flight, Error> {
        if self
            .device
            .presenter
            .as_ref()
            .is_some_and(wsi::presenter::Presenter::busy)
        {
            return Err(Error::Busy);
        }
        if self.failed {
            return Err(Error::Unsupported(
                "renderer requires recreation after submission failure",
            ));
        }
        self.retire()?;
        let lane = self.selector.active();
        let mut flight = match self.idle[lane].pop() {
            Some(flight) => flight,
            None if self.created[lane] < self.slots => {
                let flight = Flight::new(Rc::clone(&self.device), lane)?;
                self.created[lane] += 1;
                flight
            }
            None => return Err(Error::Busy),
        };
        if let Err(error) = flight.start() {
            self.idle[lane].push(flight);
            return Err(error);
        }
        Ok(flight)
    }
    fn capture_flight(&mut self) -> Result<Flight, Error> {
        if self.failed {
            return Err(Error::Unsupported(
                "renderer requires recreation after submission failure",
            ));
        }
        self.retire()?;
        let mut flight = match self.capture_idle.pop() {
            Some(flight) => flight,
            None if self.capture_created < CAPTURE_SLOTS => {
                let flight = Flight::new_capture(Rc::clone(&self.device))?;
                self.capture_created += 1;
                flight
            }
            None => return Err(Error::Busy),
        };
        if let Err(error) = flight.start() {
            self.capture_idle.push(flight);
            return Err(error);
        }
        flight.background = true;
        Ok(flight)
    }
    pub(super) fn wait(&mut self, sync: &SyncPoint) -> Result<(), Error> {
        if sync.is_reached() {
            return Ok(());
        }
        if self.pending_waits.len() >= 4096 {
            return Err(Error::Invalid("too many queued sync waits"));
        }
        self.pending_waits
            .push(sync.export().ok_or(Error::Unsupported(
                "GPU wait requires an exportable sync-file",
            ))?);
        Ok(())
    }
}
