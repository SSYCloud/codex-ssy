//! Exercise mutating fcntls through read-only descriptors in actual Seatbelt children.

#![cfg(target_os = "macos")]

use std::fs;
use std::os::macos::fs::MetadataExt;
use std::path::Path;

const F_MAKECOMPRESSED: libc::c_int = 80;
const FIXTURE_ENV: &str = "CODEX_SEATBELT_FCNTL_FIXTURE";
const EXPECTATION_ENV: &str = "CODEX_SEATBELT_FCNTL_EXPECTATION";
const TRANSFER_UNSUPPORTED: &str = "F_TRANSFEREXTENTS positive control unsupported";
const FILES: [&str; 3] = ["canary", "workspace/donor", "receiver"];

#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    bytes: Vec<u8>,
    blocks: u64,
    flags: u32,
    modified: (i64, i64),
    changed: (i64, i64),
}

fn snapshots(directory: &Path) -> Vec<Snapshot> {
    FILES
        .iter()
        .map(|name| {
            let path = directory.join(name);
            let metadata = fs::metadata(&path).expect("canary metadata");
            Snapshot {
                bytes: fs::read(path).expect("canary contents"),
                blocks: metadata.st_blocks(),
                flags: metadata.st_flags(),
                modified: (metadata.st_mtime(), metadata.st_mtime_nsec()),
                changed: (metadata.st_ctime(), metadata.st_ctime_nsec()),
            }
        })
        .collect()
}
