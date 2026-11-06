//! Backdrop boundaries split scene drawing within one submission. Each flight owns three
//! reusable scratch images; no pass reads from its own attachment or storage target.
//! A rounded mask applies only to the final copy back into the scene, so the filter still
//! samples the backdrop around the shape and pixels outside it keep the unfiltered scene.
use super::{
    Composition, Draw, Engine, Error, FilterEffect, Flight, Image, RoundedMask, barrier,
    create_image, target_layout,
};
use ash::vk;
use smithay::backend::{allocator::Fourcc, renderer::TextureFilter};
use std::rc::Rc;

impl Engine {
    pub(super) fn record_scene(
        &self,
        flight: &mut Flight,
        target: &Image,
        draws: &[Draw],
    ) -> Result<(), Error> {
        let layout = target_layout(self.device.composition);
        barrier(flight, target, layout, layout, false, false);
        match self.device.composition {
            Composition::Graphics => self.record_rendering(flight, target, draws),
            Composition::Compute => self.record_composition(flight, target, draws),
        }
    }

    pub(super) fn record_blurred_scene(
        &self,
        flight: &mut Flight,
        target: &Image,
        draws: &[Draw],
    ) -> Result<(), Error> {
        if flight
            .blur_images
            .first()
            .is_some_and(|image| image.width != target.width || image.height != target.height)
        {
            flight.blur_images.clear();
        }
        while flight.blur_images.len() < 3 {
            let size = (
                i32::try_from(target.width).map_err(|_| Error::Invalid("blur width"))?,
                i32::try_from(target.height).map_err(|_| Error::Invalid("blur height"))?,
            )
                .into();
            flight.blur_images.push(create_image(
                &self.device,
                Fourcc::Xbgr8888,
                size,
                None,
                true,
            )?);
        }
        let images = flight.blur_images.clone();
        let [scene, horizontal, vertical] = images.as_slice() else {
            unreachable!("three scratch images")
        };
        let writable = target_layout(self.device.composition);
        let sampled = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
        for image in &images {
            barrier(flight, image, image.layout.get(), sampled, false, false);
        }
        barrier(flight, scene, sampled, writable, false, false);
        self.record_scene(
            flight,
            scene,
            &[Draw::Clear {
                color: [0.0, 0.0, 0.0, 1.0],
                scissor: [0, 0, target.width, target.height],
            }],
        )?;
        let mut start = 0;
        for (index, draw) in draws.iter().enumerate() {
            let Draw::Blur {
                scissor,
                settings,
                mask,
            } = draw
            else {
                continue;
            };
            self.record_scene(flight, scene, &draws[start..index])?;
            barrier(flight, scene, writable, sampled, false, false);
            self.filter_backdrop(
                flight,
                [scene, horizontal, vertical],
                *scissor,
                *settings,
                *mask,
            )?;
            barrier(flight, scene, sampled, writable, false, false);
            start = index + 1;
        }
        self.record_scene(flight, scene, &draws[start..])?;
        barrier(flight, scene, writable, sampled, false, false);
        self.record_scene(
            flight,
            target,
            &[quad(scene, [0, 0, target.width, target.height], None)],
        )?;
        flight.images.extend(images);
        Ok(())
    }

    fn filter_backdrop(
        &self,
        flight: &mut Flight,
        [scene, horizontal, vertical]: [&Rc<Image>; 3],
        scissor: [u32; 4],
        settings: crate::BlurSettings,
        mask: Option<RoundedMask>,
    ) -> Result<(), Error> {
        let mut source = scene;
        for pass in 0..settings.passes {
            let remaining = settings.passes - pass - 1;
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "validated radius is finite and 1..=32"
            )]
            let radius = settings.size.ceil() as u32;
            let horizontal_region =
                expand(scissor, radius * remaining, radius * (remaining + 1), scene);
            let vertical_region = expand(scissor, radius * remaining, radius * remaining, scene);
            let width = f32::from(
                u16::try_from(scene.width)
                    .map_err(|_| Error::Invalid("blur width exceeds 65535"))?,
            );
            let height = f32::from(
                u16::try_from(scene.height)
                    .map_err(|_| Error::Invalid("blur height exceeds 65535"))?,
            );
            let h = FilterEffect::Blur {
                parameters: [settings.size / (2.0 * width), 0.0, 1.0, 1.0],
                bias: [0.0; 4],
            };
            let last = remaining == 0;
            let v = FilterEffect::Blur {
                parameters: [
                    0.0,
                    settings.size / (2.0 * height),
                    if last { settings.saturation } else { 1.0 },
                    if last { settings.contrast } else { 1.0 },
                ],
                bias: if last {
                    [
                        settings.color_bias[0],
                        settings.color_bias[1],
                        settings.color_bias[2],
                        0.0,
                    ]
                } else {
                    [0.0; 4]
                },
            };
            self.filter_pass(flight, source, horizontal, horizontal_region, Some(h))?;
            self.filter_pass(flight, horizontal, vertical, vertical_region, Some(v))?;
            source = vertical;
        }
        self.filter_pass(
            flight,
            vertical,
            scene,
            scissor,
            mask.map(FilterEffect::RoundedMask),
        )?;
        Ok(())
    }

    fn filter_pass(
        &self,
        flight: &mut Flight,
        source: &Rc<Image>,
        target: &Image,
        scissor: [u32; 4],
        effect: Option<FilterEffect>,
    ) -> Result<(), Error> {
        let sampled = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
        let writable = target_layout(self.device.composition);
        barrier(flight, target, sampled, writable, false, false);
        self.record_scene(flight, target, &[quad(source, scissor, effect)])?;
        barrier(flight, target, writable, sampled, false, false);
        Ok(())
    }
}

fn quad(image: &Rc<Image>, scissor: [u32; 4], effect: Option<FilterEffect>) -> Draw {
    let opaque = if matches!(effect, Some(FilterEffect::RoundedMask(_))) {
        Vec::new()
    } else {
        vec![scissor]
    };
    Draw::Quad {
        image: Some(Rc::clone(image)),
        vertices: [
            [-1.0, -1.0, 0.0, 0.0],
            [1.0, -1.0, 1.0, 0.0],
            [-1.0, 1.0, 0.0, 1.0],
            [1.0, 1.0, 1.0, 1.0],
        ],
        color: [1.0; 4],
        scissors: vec![scissor],
        opaque,
        filter: TextureFilter::Linear,
        effect,
    }
}

fn expand([x, y, w, h]: [u32; 4], horizontal: u32, vertical: u32, target: &Image) -> [u32; 4] {
    let left = x.saturating_sub(horizontal);
    let top = y.saturating_sub(vertical);
    let right = x
        .saturating_add(w)
        .saturating_add(horizontal)
        .min(target.width);
    let bottom = y
        .saturating_add(h)
        .saturating_add(vertical)
        .min(target.height);
    [left, top, right - left, bottom - top]
}
