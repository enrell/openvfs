//! Mounts several host folders as overlay layers with case folding (the
//! shape of a modded game) until stdin closes:
//! `cargo run -p openvfs-fuse --example layers -- <upper> <mount-point> <layer>...`
//! (first layer = highest priority).

use std::path::PathBuf;
use std::sync::Arc;

use openvfs::{CaseFoldFs, FileSystem, OverlayFs, PhysicalFs};
use openvfs_fuse::{Mount, MountOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<PathBuf> = std::env::args().skip(1).map(PathBuf::from).collect();
    let [upper, point, layers @ ..] = args.as_slice() else {
        return Err("usage: layers <upper> <mount-point> <layer>...".into());
    };
    let mut lowers: Vec<Arc<dyn FileSystem>> = Vec::new();
    for dir in layers {
        lowers.push(Arc::new(CaseFoldFs::new(PhysicalFs::read_only(dir)?)));
    }
    let overlay =
        OverlayFs::with_layers(Arc::new(CaseFoldFs::new(PhysicalFs::new(upper)?)), lowers).case_insensitive(true);
    let mount = Mount::mount(overlay, point, MountOptions::default().case_insensitive(true))?;
    eprintln!("{} layers at {} (enter or EOF to stop)", layers.len(), mount.mountpoint().display());
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    mount.unmount()?;
    Ok(())
}
