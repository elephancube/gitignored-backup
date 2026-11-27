//! Core logic for gitignored-backup. Pure Rust, no Tauri dependency.

pub mod cloud;
pub mod config;
pub mod copier;
pub mod crypto;
pub mod dest;
pub mod fsinfo;
pub mod logger;
pub mod manifest;
pub mod planner;
pub mod restore;
pub mod runner;
pub mod scanner;
pub mod scheduler;
pub mod stats;
pub mod watcher;

#[cfg(test)]
mod tests {
    #[test]
    fn tempdir_works() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(dir.path().exists());
    }
}
