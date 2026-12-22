//! Direct scanout outcomes for native frames, for logs and the frame trace.
//!
//! A frame has a scanout candidate when an element other than the cursor covers the whole
//! output, as a fullscreen window does. Smithay's [`DrmCompositor`] then tries to show that
//! element's client buffer on the primary plane instead of compositing it. [`Scanout`] names
//! the outcome and, when the candidate was composited, the first reason that applies.
//!
//! [`DrmCompositor`]: smithay::backend::drm::compositor::DrmCompositor
use smithay::{
    backend::renderer::element::{
        Element, Kind, RenderElementPresentationState, RenderElementStates, RenderingReason,
    },
    utils::{Physical, Rectangle, Scale},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scanout {
    /// No element other than the cursor covers the output.
    NoCandidate,
    /// The candidate's client buffer is on the primary plane; the frame needs no composition.
    Direct,
    /// Elements other than the cursor are above the candidate and would need overlay planes.
    Occluded,
    /// The candidate has no client buffer KMS could show: shared memory, decorations, a window
    /// animation or an effect such as a backdrop blur sampling it.
    NoClientBuffer,
    /// No KMS plane accepts the buffer's format and modifier; the client gets scanout feedback.
    FormatUnsupported,
    /// The atomic test commit with the buffer on a plane failed.
    TestFailed,
    /// Smithay composited the buffer without trying a plane: blended alpha, a transform, a
    /// cropped or scaled source, or a plane already in use.
    NotAttempted,
}

impl Scanout {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::NoCandidate => "no_candidate",
            Self::Direct => "direct",
            Self::Occluded => "occluded",
            Self::NoClientBuffer => "no_client_buffer",
            Self::FormatUnsupported => "format_unsupported",
            Self::TestFailed => "test_failed",
            Self::NotAttempted => "not_attempted",
        }
    }

    /// Classifies a rendered frame from its front-to-back `elements`, the `output` rectangle
    /// in the elements' coordinates, the presentation states the frame produced, whether the
    /// primary plane shows an element instead of the swapchain, and whether an element has a
    /// client buffer KMS could show.
    pub(crate) fn classify<E: Element>(
        elements: &[E],
        output: Rectangle<i32, Physical>,
        states: &RenderElementStates,
        primary_is_element: bool,
        client_buffer: impl FnOnce(&E) -> bool,
    ) -> Self {
        let scale = Scale::from(1.0);
        let mut above = 0usize;
        let Some(candidate) = elements.iter().find(|element| {
            if element.kind() == Kind::Cursor {
                return false;
            }
            let covers = element.geometry(scale).contains_rect(output);
            if !covers {
                above += 1;
            }
            covers
        }) else {
            return Self::NoCandidate;
        };
        let presentation = states
            .element_render_state(candidate.id().clone())
            .map(|state| state.presentation_state);
        Self::decide(
            primary_is_element,
            above,
            client_buffer(candidate),
            presentation,
        )
    }

    fn decide(
        primary_is_element: bool,
        above: usize,
        client_buffer: bool,
        presentation: Option<RenderElementPresentationState>,
    ) -> Self {
        match presentation {
            Some(RenderElementPresentationState::ZeroCopy) if primary_is_element => {
                return Self::Direct;
            }
            Some(RenderElementPresentationState::Rendering {
                reason: Some(RenderingReason::FormatUnsupported),
            }) => return Self::FormatUnsupported,
            Some(RenderElementPresentationState::Rendering {
                reason: Some(RenderingReason::ScanoutFailed),
            }) => return Self::TestFailed,
            _ => {}
        }
        if above > 0 {
            Self::Occluded
        } else if !client_buffer {
            Self::NoClientBuffer
        } else {
            Self::NotAttempted
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RENDERED: Option<RenderElementPresentationState> =
        Some(RenderElementPresentationState::Rendering { reason: None });

    #[test]
    fn outcomes_name_the_first_reason_a_fullscreen_buffer_was_composited() {
        let zero_copy = Some(RenderElementPresentationState::ZeroCopy);
        assert_eq!(Scanout::decide(true, 0, true, zero_copy), Scanout::Direct);
        let unsupported = Some(RenderElementPresentationState::Rendering {
            reason: Some(RenderingReason::FormatUnsupported),
        });
        assert_eq!(
            Scanout::decide(false, 0, true, unsupported),
            Scanout::FormatUnsupported
        );
        let failed = Some(RenderElementPresentationState::Rendering {
            reason: Some(RenderingReason::ScanoutFailed),
        });
        assert_eq!(Scanout::decide(false, 2, true, failed), Scanout::TestFailed);
        assert_eq!(Scanout::decide(false, 1, true, RENDERED), Scanout::Occluded);
        assert_eq!(
            Scanout::decide(false, 0, false, RENDERED),
            Scanout::NoClientBuffer
        );
        assert_eq!(
            Scanout::decide(false, 0, true, RENDERED),
            Scanout::NotAttempted
        );
        // A buffer on an overlay plane still leaves the primary plane composited.
        assert_eq!(
            Scanout::decide(false, 0, true, zero_copy),
            Scanout::NotAttempted
        );
    }

    #[test]
    fn only_an_element_covering_the_output_is_a_candidate() {
        use smithay::backend::renderer::element::solid::{
            SolidColorBuffer, SolidColorRenderElement,
        };
        let output = Rectangle::from_size((100, 50).into());
        let element = |size: (i32, i32), kind| {
            SolidColorRenderElement::from_buffer(
                &SolidColorBuffer::new(size, [1.0; 4]),
                (0, 0),
                1.0,
                1.0,
                kind,
            )
        };
        let states = RenderElementStates::default();
        let small = [element((99, 50), Kind::Unspecified)];
        assert_eq!(
            Scanout::classify(&small, output, &states, false, |_| false),
            Scanout::NoCandidate
        );
        // The cursor never counts as covering or occluding; solid colors have no client buffer.
        let full = [
            element((200, 200), Kind::Cursor),
            element((100, 50), Kind::Unspecified),
        ];
        assert_eq!(
            Scanout::classify(&full, output, &states, false, |_| false),
            Scanout::NoClientBuffer
        );
        let occluded = [
            element((10, 10), Kind::Unspecified),
            element((100, 50), Kind::Unspecified),
        ];
        assert_eq!(
            Scanout::classify(&occluded, output, &states, false, |_| true),
            Scanout::Occluded
        );
    }
}
