//! End-to-end injection test.
//!
//! Runs `synth-game` twice — once plainly (baseline) and once under
//! `openvfs-inject` with `openvfs_hook.dll` + an `OPENVFS_HOOK_CONFIG`
//! pointing at a synthetic layer stack — and asserts that the injected run
//! observes the merged view while the baseline sees the raw base directory.
//!
//! The injected run is **opt-in**: without `OPENVFS_HOOK_E2E=1` it is skipped,
//! so `cargo test --workspace` stays green on a machine where injection is not
//! welcome (AV/policy). Once asked for, anything that keeps it from running is
//! a failure. CI asks for it.
//!
//!     OPENVFS_HOOK_E2E=1 cargo test -p openvfs-hook --test e2e

#![cfg(all(windows, target_arch = "x86_64"))]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Fixture tree laid out under a tempdir. `base` is the "game data" dir; the
/// mods overlay it.
struct Fixture {
    dir: tempfile::TempDir,
    root: PathBuf,
    overwrite: PathBuf,
    mod_hi: PathBuf,
    mod_lo: PathBuf,
}

/// What `synth-game` writes through unusual spellings of the root.
const SPELLINGS: [&str; 5] = ["rooted.txt", "drive.txt", "dotted.txt", "slashed.txt", "short.txt"];

fn write(p: &Path, s: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, s).unwrap();
}

fn make_fixture(tag: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("game");
    let overwrite = dir.path().join("overwrite");
    let mod_hi = dir.path().join("mod_hi");
    let mod_lo = dir.path().join("mod_lo");
    std::fs::create_dir_all(&overwrite).unwrap();

    write(&base.join("base.txt"), &format!("base-file-{tag}"));
    write(&base.join("shared.txt"), "from-base");
    write(&base.join("base_write.txt"), "orig");
    write(&base.join("to_delete.txt"), "del-me");
    write(&base.join("rename_src.txt"), "rename-me");
    write(&base.join("sub").join("inside.txt"), "in-sub");
    std::fs::create_dir_all(base.join("emptydir")).unwrap();

    // mod_hi wins over mod_lo wins over base.
    write(&mod_hi.join("shared.txt"), "from-mod-hi");
    write(&mod_hi.join("mod_only.txt"), "mod-hi-file");
    write(&mod_hi.join("sub").join("hi_extra.txt"), "hi-sub");
    write(&mod_lo.join("shared.txt"), "from-mod-lo");
    write(&mod_lo.join("mod2_only.txt"), "mod-lo-file");
    write(&mod_lo.join("to_delete.txt"), "del-me-lo");

    // For the data-safety scenarios.
    write(&base.join("walk").join("a").join("base.txt"), "w");
    write(&mod_hi.join("walk").join("a").join("hi.txt"), "w");
    write(&mod_lo.join("walk").join("b").join("lo.txt"), "w");
    write(&base.join("Case.txt"), "case");
    write(&base.join("tree").join("base.txt"), "base");
    write(&mod_hi.join("tree").join("hi.txt"), "hi");
    write(&mod_lo.join("tree").join("sub").join("lo.txt"), "lo");
    write(&base.join("mm.txt"), "mm");
    write(&mod_hi.join("handle_del.txt"), "del");
    write(&mod_hi.join("handle_ren.txt"), "ren");
    write(&mod_hi.join("modtree").join("x.txt"), "x");
    write(&base.join("saves").join("slot.sav"), "old");
    write(&base.join("slots").join("base.sav"), "old");
    write(&mod_lo.join("slots").join("mod.sav"), "old");
    for name in SPELLINGS {
        write(&base.join(name), "orig");
    }

    Fixture { dir, root: base, overwrite, mod_hi, mod_lo }
}

fn write_config(fx: &Fixture) -> PathBuf {
    let cfg = serde_json::json!({
        "virtual_root": fx.root,
        "overwrite": fx.overwrite,
        "layers": [
            { "name": "mod-hi", "dir": fx.mod_hi, "enabled": true },
            { "name": "mod-lo", "dir": fx.mod_lo, "enabled": true },
            { "name": "disabled-mod", "dir": fx.dir.path().join("nope"), "enabled": false },
        ],
    });
    let path = fx.dir.path().join("openvfs.json");
    std::fs::write(&path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
    path
}

fn run_synth(root: &Path, out: &Path) -> std::io::Result<std::process::Output> {
    Command::new(env!("CARGO_BIN_EXE_synth-game")).arg(root).arg("--out").arg(out).output()
}

fn parse(out_path: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(out_path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// The hook DLL. Cargo tells a test where the binaries are but not where a
/// cdylib ends up, so ask it: the build has nothing to do when the DLL is there.
fn hook_dll() -> PathBuf {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut build = Command::new(cargo);
    build.args(["build", "-p", "openvfs-hook", "--lib", "--message-format=json"]);
    if !cfg!(debug_assertions) {
        build.arg("--release");
    }
    let output = build.current_dir(env!("CARGO_MANIFEST_DIR")).output().expect("run cargo build");
    assert!(output.status.success(), "cargo build failed:\n{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|message| message["filenames"].as_array().cloned())
        .flatten()
        .filter_map(|file| file.as_str().map(PathBuf::from))
        .find(|file| file.file_name().is_some_and(|name| name == "openvfs_hook.dll"))
        .expect("cargo build reported no openvfs_hook.dll")
}

fn assert_shared_view(lines: &HashMap<String, String>) {
    assert_eq!(lines["shared"], "from-mod-hi", "higher-priority layer must win");
    assert_eq!(lines["modonly"], "mod-hi-file", "mod-only file must resolve");
    let list = &lines["list_std"];
    for name in ["base.txt", "shared.txt", "mod_only.txt", "mod2_only.txt", "sub"] {
        assert!(list.split(',').any(|n| n == name), "merged listing must contain {name}: {list}");
    }
    let list_ff = &lines["list_ff"];
    assert!(list_ff.split(',').any(|n| n == "mod_only.txt"), "FindFirstFileW listing: {list_ff}");
    assert!(list_ff.split(',').any(|n| n == "mod2_only.txt"), "FindFirstFileW listing: {list_ff}");
    assert!(lines["attr_shared"].starts_with("0x"), "attr_shared: {}", lines["attr_shared"]);
    assert_eq!(lines["attr_missing"], "err:2", "missing file → ERROR_FILE_NOT_FOUND");
    assert_eq!(lines["missing"], "err:2");
    assert_eq!(lines["write_new"], "ok");
    assert_eq!(lines["readback_new"], "created-by-game");
    assert_eq!(lines["write_over"], "ok");
    assert_eq!(lines["readback_over"], "modified-by-game");
    assert_eq!(lines["mkdir"], "ok");
    assert_eq!(lines["mkdir_nested"], "ok");
    assert_eq!(lines["mkdir_exist"], "err:183", "existing dir → ERROR_ALREADY_EXISTS");
    assert_eq!(lines["delete"], "ok");
    assert_eq!(lines["deleted_still"], "false", "whiteout must hide deleted file");
    assert_eq!(lines["delete_missing"], "err:2");
    assert_eq!(lines["rename"], "ok");
    assert_eq!(lines["renamed_read"], "rename-me");
    assert_eq!(lines["copy"], "ok");
    assert!(lines["copied_read"].starts_with("base-file"));
    assert_eq!(lines["relative"], lines["base"], "relative paths must resolve");
}

#[test]
fn injected_process_sees_merged_view() {
    // Baseline run always happens (it exercises no hooks at all).
    let fx_plain = make_fixture("p");
    let out_plain = fx_plain.dir.path().join("out_plain.txt");
    let output = run_synth(&fx_plain.root, &out_plain).expect("run synth-game");
    assert!(output.status.success(), "synth-game failed: {output:?}");
    let plain = parse(&out_plain);
    assert_eq!(plain["shared"], "from-base", "baseline must see only the base layer");
    assert_eq!(plain["modonly"], "err:2");
    assert_eq!(plain["deleted_still"], "false", "baseline delete is real");

    if std::env::var("OPENVFS_HOOK_E2E").as_deref() != Ok("1") {
        eprintln!("skipping injected run: set OPENVFS_HOOK_E2E=1 to enable");
        return;
    }
    let dll = hook_dll();

    let fx = make_fixture("v");
    let cfg = write_config(&fx);
    let out_path = fx.dir.path().join("out.txt");
    let log_path = fx.dir.path().join("hook.log");

    let inject = env!("CARGO_BIN_EXE_openvfs-inject");
    let synth = env!("CARGO_BIN_EXE_synth-game");
    let output = Command::new(inject)
        .arg("--dll")
        .arg(&dll)
        .arg("--")
        .arg(synth)
        .arg(&fx.root)
        .arg("--out")
        .arg(&out_path)
        .env("OPENVFS_HOOK_CONFIG", &cfg)
        .env("OPENVFS_HOOK_LOG", &log_path)
        .output()
        .expect("run openvfs-inject");

    let stderr = String::from_utf8_lossy(&output.stderr);
    eprintln!("injector stderr:\n{stderr}");
    // A code in 64..128 is the injector itself failing; anything else is the child's.
    assert!(output.status.success(), "injected run failed: status={:?}\nstderr:\n{stderr}", output.status);

    if let Ok(log) = std::fs::read_to_string(&log_path) {
        eprintln!("hook log:\n{log}");
    }
    let lines = parse(&out_path);
    assert_shared_view(&lines);

    // Filesystem-level assertions: writes land in overwrite only; layers and
    // base are untouched.
    assert_eq!(std::fs::read_to_string(fx.overwrite.join("new_file.txt")).unwrap(), "created-by-game");
    assert_eq!(std::fs::read_to_string(fx.overwrite.join("base_write.txt")).unwrap(), "modified-by-game");
    assert_eq!(
        std::fs::read_to_string(fx.root.join("base_write.txt")).unwrap(),
        "orig",
        "base layer must stay pristine"
    );
    assert!(fx.overwrite.join("to_delete.txt.ovh-deleted").exists(), "expected whiteout marker");
    assert!(fx.root.join("to_delete.txt").exists(), "base file must not be physically deleted");
    assert_eq!(
        std::fs::read_to_string(fx.mod_hi.join("shared.txt")).unwrap(),
        "from-mod-hi",
        "mod layer content untouched"
    );
    assert_eq!(
        std::fs::read_to_string(fx.root.join("shared.txt")).unwrap(),
        "from-base",
        "layer/base content untouched"
    );
    assert!(!fx.root.join("new_file.txt").exists(), "write must not land in base");
    assert!(fx.overwrite.join("newdir").join("inner.txt").exists());
    assert_eq!(std::fs::read_to_string(fx.overwrite.join("renamed_dst.txt")).unwrap(), "rename-me");
    assert!(fx.overwrite.join("rename_src.txt.ovh-deleted").exists(), "rename should whiteout src");

    for (key, expected) in [
        ("walk", "a,a/base.txt,a/hi.txt,b,b/lo.txt"),
        ("open_searches", "64"),
        ("save_write", "ok"),
        ("replace_fail", "err:2"),
        ("save_after", "save"),
        ("recase", "ok"),
        ("recase_read", "case"),
        ("movedir", "ok"),
        ("moved_list", "base.txt,hi.txt,sub"),
        ("moved_deep", "lo"),
        ("tree_left", "false"),
        ("move_modified", "ok"),
        ("mm_left", "false"),
        ("mm_read", "changed"),
        ("handle_delete", "ok"),
        ("handle_deleted_left", "false"),
        ("handle_rename", "ok"),
        ("handle_renamed_read", "ren"),
        ("handle_old_left", "false"),
        ("remove_all", "err:5"),
        ("saves_delete", "ok"),
        ("saves_rmdir", "ok"),
        ("saves_mkdir", "ok"),
        ("saves_empty", ""),
        ("saves_old", "false"),
        ("saves_write", "ok"),
        ("saves_list", "new.sav"),
        ("slots_away", "ok"),
        ("slots_back", "ok"),
        ("slots_list", "new.sav"),
        ("saves_left", "false"),
        ("spell_rooted", "ok"),
        ("spell_drive", "ok"),
        ("spell_dotted", "ok"),
        ("spell_slashed", "ok"),
        ("spell_short", "ok"),
        ("nul", "ok"),
    ] {
        assert_eq!(lines[key], expected, "{key}");
    }
    for file in [
        fx.mod_hi.join("handle_del.txt"),
        fx.mod_hi.join("handle_ren.txt"),
        fx.mod_hi.join("modtree").join("x.txt"),
        fx.mod_hi.join("tree").join("hi.txt"),
        fx.mod_lo.join("tree").join("sub").join("lo.txt"),
        fx.root.join("tree").join("base.txt"),
        fx.root.join("Case.txt"),
        fx.root.join("mm.txt"),
        fx.root.join("saves").join("slot.sav"),
        fx.root.join("slots").join("base.sav"),
    ] {
        assert!(file.exists(), "layer and base files stay: {}", file.display());
    }
    for name in SPELLINGS {
        assert_eq!(std::fs::read_to_string(fx.root.join(name)).unwrap(), "orig", "{name} must not be written in place");
        assert_eq!(std::fs::read_to_string(fx.overwrite.join(name)).unwrap(), "changed", "{name}");
    }
}
