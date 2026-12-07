//! Scratch directory trees for tests that fake /sys and /dev.

use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The uevent of the panel's HID device, as the kernel writes it.
pub const PANEL_UEVENT: &str =
    "DRIVER=hid-generic\nHID_ID=0003:00002022:00000522\nHID_NAME=DINK_HID_DEVICE\n";

/// A private directory under the system temp dir, removed when dropped.
pub struct TempTree(PathBuf);

impl TempTree {
    /// Creates a fresh 0700 directory. The name is predictable, so a path that
    /// already exists is skipped, never reused: in a shared /tmp it could
    /// belong to someone else and hold symlinks that writes would follow.
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        for _ in 0..1000 {
            let dir = std::env::temp_dir().join(format!(
                "antec-display-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return TempTree(dir),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => panic!("create {}: {e}", dir.display()),
            }
        }
        panic!("no free temp dir name after 1000 tries");
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    pub fn write(&self, rel: &str, contents: &str) {
        let p = self.path(rel);
        fs::create_dir_all(p.parent().unwrap()).expect("create parent");
        fs::write(&p, contents).expect("write file");
    }

    pub fn mkdir(&self, rel: &str) {
        fs::create_dir_all(self.path(rel)).expect("create dir");
    }

    /// Creates `link` pointing at `target`, both relative to the tree.
    pub fn symlink(&self, link: &str, target: &str) {
        let l = self.path(link);
        fs::create_dir_all(l.parent().unwrap()).expect("create parent");
        std::os::unix::fs::symlink(self.path(target), &l).expect("symlink");
    }

    pub fn remove(&self, rel: &str) {
        let p = self.path(rel);
        if p.is_dir() && !p.is_symlink() {
            fs::remove_dir_all(&p).expect("remove dir");
        } else {
            fs::remove_file(&p).expect("remove file");
        }
    }

    /// Lays out a hidraw node the way the kernel does: the class entry under
    /// `class/` is a symlink into the device tree, and `device` links back to
    /// the HID device holding `uevent`. Nothing is created under `dev/`.
    pub fn hidraw(&self, node: &str, uevent: &str) {
        let hid = format!("devices/{node}-hid");
        self.write(&format!("{hid}/uevent"), uevent);
        self.mkdir(&format!("{hid}/hidraw/{node}"));
        self.symlink(&format!("{hid}/hidraw/{node}/device"), &hid);
        self.symlink(&format!("class/{node}"), &format!("{hid}/hidraw/{node}"));
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
