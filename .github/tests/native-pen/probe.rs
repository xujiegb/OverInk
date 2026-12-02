#![forbid(unsafe_code)]

use super::*;

const TITLE: &str = "OverInk native pen CI";

pub(crate) fn run() -> Result<(), String> {
    let runtime = Runtime::new(false, false, false)?;
    let window = Window::new(&runtime, TITLE, 480, 320, true)?;
    let renderer = Renderer::new(&window, true)?;
    window.set_geometry(64, 64, 480, 320)?;
    window.set_always_on_top(true);
    window.show(true)?;
    renderer.clear([1.; 4])?;
    renderer.present()?;
    window.raise();
    window.sync_and_pump_events();
    while poll_event(&mut SDL_Event::default()) {}

    let state = tempfile::tempdir().map_err(|error| error.to_string())?;
    let mut app = App::new(false, 0, Vec::new(), state.path(), Preferences::default());
    #[cfg(target_os = "macos")]
    {
        let monitor = crate::native::macos::PencilModeMonitor::install()?;
        exercise(&mut app, &window, |app| {
            if !crate::native::macos::overink_ci_post_pencil() {
                return Err("AppKit could not post the test event".into());
            }
            let event = receive(|_, ty| monitor.matches(ty))?;
            let switched = app.pen_mode_event(&event, true, monitor.matches(event_type(&event)));
            let mut event = SDL_Event::default();
            while wait_for_event(&mut event, 40) {
                if monitor.matches(event_type(&event)) {
                    return Err("One AppKit gesture queued multiple SDL events".into());
                }
            }
            Ok(switched)
        })
    }
    #[cfg(target_os = "windows")]
    {
        let path = std::env::var_os("OVERINK_CI_PEN_INJECTOR").ok_or("Missing pen injector")?;
        let mut child = std::process::Command::new(path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| error.to_string())?;
        let result = (|| {
            use std::io::Write;
            let mut input = child.stdin.take().ok_or("Missing injector stdin")?;
            let mut send = |command| {
                input
                    .write_all(&[command])
                    .map_err(|error| error.to_string())
            };
            send(b'h')?;
            if let Err(error) = receive(|event, ty| {
                matches!(ty, SDL_EVENT_PEN_PROXIMITY_IN | SDL_EVENT_PEN_MOTION)
                    && event_window(event, ty) == Some(window.id)
            }) {
                if cfg!(target_arch = "aarch64")
                    && child
                        .try_wait()
                        .map_err(|error| error.to_string())?
                        .is_some_and(|status| status.code() == Some(77))
                {
                    return Ok(false);
                }
                return Err(error);
            }
            exercise(&mut app, &window, |app| {
                side_buttons(app, |down| {
                    send(if down { b'd' } else { b'u' })?;
                    receive_button(window.id, down)
                })
            })?;
            send(b'q')?;
            Ok(true)
        })();
        if result.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().map_err(|error| error.to_string())?;
        if !result? {
            println!(
                "::warning::Windows ARM64 desktop blocked native window hits. Running SDL queue replay instead."
            );
            return exercise(&mut app, &window, |app| {
                side_buttons(app, |down| {
                    let ty = if down {
                        SDL_EVENT_PEN_BUTTON_DOWN
                    } else {
                        SDL_EVENT_PEN_BUTTON_UP
                    };
                    let mut event = event_packet!(pbutton: SDL_PenButtonEvent;
                        r#type: ty, windowID: window.id, which: SDL_PenID(1), button: 1, down);
                    if !crate::sdl::ci_queue_pen_button(&mut event) {
                        return Err("Could not queue the replay side-button packet".into());
                    }
                    receive_button(window.id, down)
                })
            });
        }
        if !status.success() {
            return Err(format!("Windows pen injector exited with {status}"));
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
fn side_buttons(
    app: &mut App,
    mut edge: impl FnMut(bool) -> Result<SDL_Event, String>,
) -> Result<bool, String> {
    let mut switched = false;
    for (index, down) in [true, false, true, false].into_iter().enumerate() {
        let changed = app.pen_mode_event(&edge(down)?, true, false);
        if index == 2 {
            switched = changed;
        } else if changed {
            return Err("A single side-button press or release switched tools".into());
        }
    }
    Ok(switched)
}

#[cfg(target_os = "windows")]
fn receive_button(window: SDL_WindowID, down: bool) -> Result<SDL_Event, String> {
    receive(|event, _| {
        pen_button_event(event).is_some_and(|button| {
            button.windowID == window && button.button == 1 && button.down == down
        })
    })
}

fn exercise(
    app: &mut App,
    window: &Window,
    mut gesture: impl FnMut(&mut App) -> Result<bool, String>,
) -> Result<(), String> {
    for tool in Tool::ALL {
        app.use_tool(tool);
        let expected = if tool == Tool::Pen {
            Tool::Eraser
        } else {
            Tool::Pen
        };
        assert!(gesture(app)?, "{tool:?} did not switch tools");
        assert_eq!(app.tool, expected);
        println!("{tool:?} -> {expected:?}");
    }
    app.use_tool(Tool::Marker);
    app.use_mouse();
    assert!(!gesture(app)? && app.pass && app.tool == Tool::Marker);
    println!("Mouse mode ignored the gesture");
    app.use_tool(Tool::Marker);
    app.screenshot.start(window, false);
    assert!(!gesture(app)? && app.screenshot.active() && app.tool == Tool::Marker);
    println!("Screenshot mode ignored the gesture");
    Ok(())
}

fn receive(matches: impl Fn(&SDL_Event, SDL_EventType) -> bool) -> Result<SDL_Event, String> {
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut event = SDL_Event::default();
    while Instant::now() < deadline {
        if wait_for_event(&mut event, 50) && matches(&event, event_type(&event)) {
            return Ok(event);
        }
    }
    Err("Timed out waiting for a native pen event in the SDL queue".into())
}
