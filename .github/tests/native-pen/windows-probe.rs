// Compiled only in a disposable CI worktree, as a child of app.
// The actual project source and release binaries remain unchanged.
#![forbid(unsafe_code)]

use super::*;

pub(crate) fn run() -> Result<(), String> {
    let runtime = Runtime::new(false, false, false)?;
    println!("SDL_DRIVER={}", crate::sdl::driver());
    let base = tempfile::tempdir().map_err(|error| error.to_string())?;
    let injector = std::env::var_os("OVERINK_CI_PEN_INJECTOR")
        .ok_or("OVERINK_CI_PEN_INJECTOR missing")?;
    let mut failures = Vec::new();
    for (overlay, warm) in [(false, false), (false, true), (true, false), (true, true)] {
        let window = Window::new(&runtime, "OverInk CI pen probe", 480, 320, overlay)?;
        let renderer = Renderer::new(&window, true)?;
        window.show(true)?;
        window.set_geometry(64, 64, 480, 320)?;
        renderer.clear([1.; 4])?;
        renderer.present()?;
        window.raise();
        window.sync_and_pump_events();
        if crate::sdl::overink_ci_trace_attach() == 0 {
            failures.push(format!("overlay={overlay} warm={warm}: trace attach failed"));
            continue;
        }
        let mut app = App::new(false, 0, Vec::new(), base.path(), Preferences::default());
        app.suspended = false;
        app.use_tool(Tool::Marker);
        let mut event = SDL_Event::default();
        while poll_event(&mut event) {}
        println!("CASE overlay={overlay} warm={warm} focused={} position={:?} size={:?}", window.input_focused(), window.position()?, window.size());
        let mut child = std::process::Command::new(&injector)
            .arg(if warm { "warm" } else { "cold" })
            .spawn()
            .map_err(|error| error.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut down = 0;
        let mut up = 0;
        let mut switched = 0;
        let mut exit = None;
        while Instant::now() < deadline {
            if wait_for_event(&mut event, 50) {
                let ty = event_type(&event);
                if let Some(button) = pen_button_event(&event) {
                    println!(
                        "SDL_BUTTON type={:?} window={} pen={} button={} down={} ns={}",
                        ty, button.windowID.0, button.which.0, button.button,
                        button.down, button.timestamp
                    );
                    if button.windowID == window.id {
                        if ty == SDL_EVENT_PEN_BUTTON_DOWN {
                            down += 1;
                            // The master detector and tool switch, with the same
                            // eligibility checks as the production drawing branch.
                            if !app.pass
                                && app.pen_double.pressed(
                                    button.which.0,
                                    button.button,
                                    button.timestamp,
                                )
                                && app.switch_pen_eraser()
                            {
                                switched += 1;
                            }
                        } else if ty == SDL_EVENT_PEN_BUTTON_UP {
                            up += 1;
                        }
                    }
                } else if let Some(motion) = pen_motion_event(&event) {
                    println!("SDL_MOTION pen={} flags={}", motion.which.0, motion.pen_state.0);
                } else if let Some(tip) = pen_touch_event(&event) {
                    println!("SDL_TIP pen={} down={}", tip.which.0, tip.down);
                } else if matches!(ty, SDL_EVENT_WINDOW_FOCUS_GAINED | SDL_EVENT_WINDOW_FOCUS_LOST) {
                    println!("SDL_FOCUS {:?}", ty);
                    if ty == SDL_EVENT_WINDOW_FOCUS_LOST {
                        app.pen_double.clear();
                    }
                }
            }
            if exit.is_none() {
                exit = child.try_wait().map_err(|error| error.to_string())?;
            }
            if exit.is_some_and(|status| !status.success()) || (exit.is_some() && down >= 2 && up >= 2) {
                break;
            }
        }
        let status = match exit {
            Some(status) => status,
            None => {
                let _ = child.kill();
                child.wait().map_err(|error| error.to_string())?
            }
        };
        println!("RESULT overlay={overlay} warm={warm} injector={status} down={down} up={up} switched={switched} tool={:?}", app.tool);
        if !status.success() || down != 2 || up != 2 || switched != 1 || app.tool != Tool::Pen {
            failures.push(format!("overlay={overlay} warm={warm}: injection={status}, down={down}, up={up}, switches={switched}"));
        }
    }
    if failures.is_empty() { Ok(()) } else { Err(failures.join("; ")) }
}
