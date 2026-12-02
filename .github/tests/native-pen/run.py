"""Build a native, main-thread probe in a disposable checkout."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


FIXTURES = Path(__file__).resolve().parent
ROOT = FIXTURES.parents[2]


def replace(path, old, new):
    source = path.read_text(encoding="utf-8")
    if source.count(old) != 1:
        raise SystemExit(f"Expected one match for {old!r} in {path.name}")
    path.write_text(source.replace(old, new), encoding="utf-8")


def append(path, source):
    with path.open("a", encoding="utf-8") as stream:
        stream.write("\n" + source)


def probe(checkout, target):
    env = dict(os.environ, CARGO_TARGET_DIR=str(ROOT / "target"))
    name = "overink-native-pen-probe"
    append(
        checkout / "Cargo.toml",
        f'[[bin]]\nname = "{name}"\npath = "src/main.rs"\n',
    )
    shutil.copyfile(FIXTURES / "probe.rs", checkout / "src/app/ci_pen_probe.rs")
    append(checkout / "src/app.rs", "pub(crate) mod ci_pen_probe;\n")
    entry = checkout / "src/main.rs"
    replace(entry, "let mut options = app::Options {",
            "if std::env::args().any(|arg| arg == \"--ci-native-pen\") {\n"
            "        return app::ci_pen_probe::run();\n"
            "    }\n"
            "    let mut options = app::Options {")

    if "windows" in target:
        replace(entry, 'windows_subsystem = "windows"', 'windows_subsystem = "console"')
        injector = checkout.parent / "pen-inject.exe"
        subprocess.run(
            ["cl.exe", "/nologo", "/W4", "/O2", "/MT", "/std:c11",
             str(FIXTURES / "windows.c"), f"/Fe:{injector}", "user32.lib"],
            cwd=checkout, env=env, check=True,
        )
        env["OVERINK_CI_PEN_INJECTOR"] = str(injector)

        append(checkout / "src/sdl.rs", """
pub(crate) fn ci_queue_pen_button(event: &mut SDL_Event) -> bool {
    sdl_native(SdlNativeAction::PushEvent(event)).succeeded()
}
""")
        name += ".exe"
    elif "apple-darwin" in target:
        bridge = checkout / "src/native/macos/direct_touch.m"
        replace(bridge, "NSEventMaskChangeMode", "NSEventMaskApplicationDefined")
        # SDL posts its own ApplicationDefined wake event. Match only the
        # fixture's subtype so waking SDL does not trigger the monitor again.
        replace(bridge, "wake(event_type);", "if (event.subtype == 116) wake(event_type);")
        append(bridge, (FIXTURES / "macos.m").read_text(encoding="utf-8"))
        replace(
            checkout / "src/native/macos/direct_touch.rs",
            "    safe fn overink_macos_focus_pencil(window_id: u32);",
            "    safe fn overink_macos_focus_pencil(window_id: u32);\n"
            "    pub(crate) safe fn overink_ci_post_pencil() -> bool;",
        )
        replace(checkout / "src/native/macos.rs", "mod direct_touch;",
                "mod direct_touch;\npub(crate) use direct_touch::overink_ci_post_pencil;")
    else:
        raise SystemExit(f"Unsupported native pen test target {target}")

    subprocess.run(
        ["cargo", "build", "--locked", "--release", "--target", target,
         "--bin", "overink-native-pen-probe"],
        cwd=checkout, env=env, check=True,
    )
    subprocess.run([str(ROOT / "target" / target / "release" / name), "--ci-native-pen"],
                   env=env, check=True, timeout=90)


with tempfile.TemporaryDirectory(prefix="overink-pen-") as temporary:
    worktree = Path(temporary) / "src"
    subprocess.run(["git", "worktree", "add", "--detach", str(worktree), "HEAD"],
                   cwd=ROOT, check=True)
    try:
        probe(worktree, sys.argv[1])
    finally:
        subprocess.run(["git", "worktree", "remove", "--force", str(worktree)],
                       cwd=ROOT, check=True)
