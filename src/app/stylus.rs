#![forbid(unsafe_code)]

// SDL timestamps are nanoseconds. A single click is deliberately not a mode
// switch: a side button may be mapped to other actions by a tablet driver.
const DOUBLE_CLICK_NS: u64 = 350_000_000;

#[derive(Default)]
pub(super) struct PenDoubleTap {
    last: Option<(u32, u8, u64)>,
}

impl PenDoubleTap {
    pub(super) fn pressed(&mut self, pen: u32, button: u8, timestamp: u64) -> bool {
        if pen == 0 || button == 0 {
            self.last = None;
            return false;
        }
        let previous = self.last.take();
        if previous.is_some_and(|(old_pen, old_button, old_timestamp)| {
            pen == old_pen
                && button == old_button
                && timestamp >= old_timestamp
                && timestamp - old_timestamp <= DOUBLE_CLICK_NS
        }) {
            return true;
        }
        self.last = Some((pen, button, timestamp));
        false
    }

    pub(super) fn clear(&mut self) {
        self.last = None;
    }
}

pub(super) struct Trace {
    file: std::fs::File,
    motion_state: Option<(u32, u32)>,
}

impl Trace {
    pub(super) fn open(video: &str, pencil: Option<u32>) -> Result<Option<Self>, String> {
        use std::io::Write;
        let Some(path) = std::env::var_os("OVERINK_PEN_TRACE") else {
            return Ok(None);
        };
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| error.to_string())?;
        writeln!(
            file,
            "OverInk {}: video={video} pencil_event={pencil:?}",
            crate::VERSION
        )
        .map_err(|error| error.to_string())?;
        Ok(Some(Self {
            file,
            motion_state: None,
        }))
    }

    pub(super) fn event(
        &mut self,
        event: &crate::sdl::SDL_Event,
        ty: crate::sdl::SDL_EventType,
        pencil: Option<u32>,
        app: &super::App,
    ) {
        use crate::sdl::*;
        use std::io::Write;
        let details = if pencil == Some(ty.0) {
            String::from("native-pencil")
        } else if let Some(button) = pen_button_event(event) {
            format!(
                "pen={} button={} down={} flags={} ns={}",
                button.which.0, button.button, button.down, button.pen_state.0, button.timestamp
            )
        } else if let Some(tip) = pen_touch_event(event) {
            format!(
                "pen={} tip={} flags={}",
                tip.which.0, tip.down, tip.pen_state.0
            )
        } else if let Some(motion) = pen_motion_event(event) {
            let state = (motion.which.0, motion.pen_state.0);
            if self.motion_state.replace(state) == Some(state) {
                return;
            }
            format!("pen={} motion-flags={}", state.0, state.1)
        } else if let Some(proximity) = pen_proximity_event(event) {
            format!("pen={} proximity", proximity.which.0)
        } else if matches!(
            ty,
            SDL_EVENT_WINDOW_FOCUS_GAINED | SDL_EVENT_WINDOW_FOCUS_LOST
        ) {
            String::from("focus")
        } else {
            return;
        };
        let _ = writeln!(
            self.file,
            "event={:#x} window={:?} {details} tool={:?} pass={} screenshot={} picking={} suspended={}",
            ty.0,
            event_window(event, ty).map(|id| id.0),
            app.tool,
            app.pass,
            app.screenshot.active(),
            app.picking,
            app.suspended
        );
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub(super) fn drawing_focus(&mut self, focused: bool) {
        use std::io::Write;
        let _ = writeln!(self.file, "drawing-focus requested; SDL focused={focused}");
    }

    pub(super) fn switched(&mut self, tool: crate::model::Tool) {
        use std::io::Write;
        let _ = writeln!(self.file, "switched -> {tool:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switches_only_after_two_matching_presses() {
        let mut detector = PenDoubleTap::default();
        assert!(!detector.pressed(1, 1, 1_000_000_000));
        assert!(detector.pressed(1, 1, 1_300_000_000));
        assert!(!detector.pressed(1, 1, 1_320_000_000));
        assert!(detector.pressed(1, 1, 1_500_000_000));
    }

    #[test]
    fn ignores_different_pens_buttons_and_old_timestamps() {
        let mut detector = PenDoubleTap::default();
        assert!(!detector.pressed(1, 1, 1_000_000_000));
        assert!(!detector.pressed(2, 1, 1_100_000_000));
        assert!(!detector.pressed(2, 2, 1_200_000_000));
        assert!(!detector.pressed(2, 2, 900_000_000));
        assert!(!detector.pressed(2, 2, 1_500_000_000));
        detector.clear();
        assert!(!detector.pressed(2, 2, 1_600_000_000));
    }
}
