//! Serves a host folder through FUSE until stdin closes or a line is entered:
//! `cargo run -p openvfs-fuse --example serve -- <folder> <mount-point> [--ci]`.
//! `--ci` folds case (`CaseFoldFs` + case-insensitive lookups), as a game
//! running under Wine wants.

use std::path::PathBuf;

use openvfs::{CaseFoldFs, PhysicalFs};
use openvfs_fuse::{Mount, MountOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let fold = args.iter().any(|a| a == "--ci");
    let paths: Vec<PathBuf> = args.iter().filter(|a| !a.starts_with("--")).map(PathBuf::from).collect();
    let [folder, point] = paths.as_slice() else {
        return Err("usage: serve <folder> <mount-point> [--ci]".into());
    };
    let options = MountOptions::default().case_insensitive(fold);
    let mount = if fold {
        Mount::mount(CaseFoldFs::new(PhysicalFs::new(folder)?), point, options)?
    } else {
        Mount::mount(PhysicalFs::new(folder)?, point, options)?
    };
    eprintln!("serving {} at {} (enter or EOF to stop)", folder.display(), mount.mountpoint().display());
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    mount.unmount()?;
    Ok(())
}
