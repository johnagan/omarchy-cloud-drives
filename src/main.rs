mod bisync;
mod cli;
mod client;
mod cloud_api;
mod cloud_changes;
mod compiled_filters;
mod config;
mod daemon;
mod drive_changes;
mod filters;
mod inotify;
mod logging;
mod paths;
mod providers;
mod rc;
mod recent;
mod sync_failure;
mod util;

fn main() {
    cli::run();
}
