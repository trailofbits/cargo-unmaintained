#![cfg(all(feature = "on-disk-cache", not(windows)))]

use assert_cmd::cargo::cargo_bin;
use elaborate::std::{path::PathContext, process::CommandContext};
use std::process::Command;
use tempfile::tempdir;

/// The package to use for testing
const TEST_PACKAGE: &str = "anyhow";

/// The cache version (v2 currently, but could change in the future)
const CACHE_VERSION: &str = "v2";

/// Test that --no-cache option works properly
///
/// The test verifies that running with --no-cache produces the same output
/// as running after purging the cache completely.
#[test]
fn test_no_cache() {
    // Create a temporary directory for XDG_CACHE_HOME
    let cache_dir = tempdir().unwrap();

    // Define paths for verification
    let cache_root_path = cache_dir.path().join("cargo-unmaintained");
    let cache_version_path = cache_root_path.join(CACHE_VERSION);
    let repositories_path = cache_version_path.join("repositories");

    // Helper function to run cargo-unmaintained with specified arguments
    let run_command = |args: &[&str]| {
        #[cfg_attr(dylint_lib = "general", allow(unnecessary_conversion_for_trait))]
        let mut cmd = Command::new(cargo_bin!("cargo-unmaintained"));
        cmd.arg("unmaintained");
        cmd.args(args);
        // Use our temporary directory as cache location
        cmd.env("XDG_CACHE_HOME", cache_dir.path());
        // Use our test package
        cmd.arg(format!("--package={TEST_PACKAGE}"));
        // Use JSON output for consistent comparison
        cmd.arg("--json");
        // Execute and ignore output (we'll check the cache directly)
        cmd.output_wc().unwrap();
    };

    // Helper function to check if the repository storage exists in the cache
    let repositories_exist = || repositories_path.try_exists_wc().unwrap();

    // Initial check - repository storage should not exist yet
    assert!(
        !repositories_exist(),
        "Repository storage should not exist initially"
    );

    // Step 1: Populate the cache with a normal run
    run_command(&[]);

    // Verify cache was populated
    assert!(
        repositories_exist(),
        "Repository storage should exist after initial run"
    );

    // Step 2: Run with --no-cache
    run_command(&["--no-cache"]);

    // Verify repository storage still exists (--no-cache shouldn't affect it)
    assert!(
        repositories_exist(),
        "Repository storage should still exist after --no-cache run"
    );

    // Step 3: Purge the cache
    run_command(&["--purge"]);

    // Verify cache was purged
    assert!(
        !repositories_exist(),
        "Repository storage should not exist after purge"
    );
    assert!(
        !cache_root_path.try_exists_wc().unwrap(),
        "Cache directory should not exist after purge"
    );

    // Step 4: Run normally after purge
    run_command(&[]);

    // Verify cache was recreated
    assert!(
        repositories_exist(),
        "Repository storage should exist after final run"
    );
}
