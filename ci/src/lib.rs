#![cfg(test)]

use assert_cmd::assert::OutputAssertExt;
use cargo_metadata::MetadataCommand;
use elaborate::std::{env::current_dir_wc, fs::read_to_string_wc};
use regex::Regex;
use similar_asserts::SimpleDiff;
use std::{ffi::OsStr, ops::Range, process::Command};
use tempfile::tempdir;
use testing::split_at_cut_lines;
use walkdir::WalkDir;

#[test]
fn clippy() {
    Command::new("cargo")
        // smoelius: Disable the next-generation trait solver to work around:
        // https://github.com/rust-lang/rust/issues/161495
        .env("RUSTFLAGS", "-Znext-solver=no")
        .args([
            "+nightly",
            "clippy",
            "--all-features",
            "--all-targets",
            "--workspace",
            "--",
            "--deny=warnings",
        ])
        .assert()
        .success();
}

#[test]
fn dylint() {
    let assert = Command::new("cargo")
        .args([
            "dylint",
            "--all",
            "--",
            "--all-features",
            "--all-targets",
            "--workspace",
        ])
        .env("DYLINT_RUSTFLAGS", "--deny warnings")
        .assert();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(assert.try_success().is_ok(), "{}", stderr);
}

#[test]
fn elaborate_disallowed_methods() {
    elaborate::disallowed_methods()
        .args(["--workspace", "--all-features", "--all-targets"])
        .assert()
        .success();
}

#[test]
fn fmt() {
    Command::new("rustup")
        .args(["run", "nightly", "cargo", "fmt", "--check"])
        .assert()
        .success();
}

#[test]
fn github_tests() {
    let metadata = MetadataCommand::new().no_deps().exec().unwrap();
    let package = metadata
        .packages
        .into_iter()
        .find(|package| package.name == "cargo-unmaintained")
        .unwrap();
    let mut metadata_tests = package
        .targets
        .into_iter()
        .filter_map(|target| {
            if target.is_test() {
                Some(target.name)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    metadata_tests.sort();

    let contents = read_to_string_wc(".github/workflows/ci.yml").unwrap();
    let document = yaml_serde::from_str::<yaml_serde::Value>(&contents).unwrap();
    let test_sequence = document
        .get("jobs")
        .and_then(|value| value.get("test"))
        .and_then(|value| value.get("strategy"))
        .and_then(|value| value.get("matrix"))
        .and_then(|value| value.get("test"))
        .and_then(yaml_serde::Value::as_sequence)
        .unwrap();
    let ci_tests = test_sequence
        .iter()
        .map(|value| value.as_str())
        .collect::<Option<Vec<_>>>()
        .unwrap();

    assert_eq!(metadata_tests, ci_tests);
}

#[test]
fn hack_feature_powerset_udeps() {
    Command::new("rustup")
        .env("RUSTFLAGS", "-D warnings")
        .args([
            "run",
            "nightly",
            "cargo",
            "hack",
            "--feature-powerset",
            "--at-least-one-of=crates-index,tame-index",
            // `tame-index` takes precedence if both backends are enabled, causing dependencies
            // used only by `crates-index` to appear unused.
            "--mutually-exclusive-features=crates-index,tame-index",
            // `test-ei` and `test-rustsec` gate only test files, and this check analyzes just the
            // library and binary. Similarly, the purpose of `__use_cargo_run_-p_ci__` is just to
            // direct users to run the `ci` binary. So including those features would only increase
            // the number of `udeps` runs.
            "--exclude-features=test-ei,test-rustsec,__use_cargo_run_-p_ci__",
            "udeps",
        ])
        .assert()
        .success();
}

#[test]
fn license() {
    let re = Regex::new(r"^[^:]*\b(Apache-2.0|BSD-3-Clause|CDLA-Permissive-2.0|ISC|MIT|Zlib)\b")
        .unwrap();

    for line in std::str::from_utf8(
        &Command::new("cargo")
            .arg("license")
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap()
    .lines()
    {
        if [
            "AGPL-3.0 (1): cargo-unmaintained",
            "AGPL-3.0 (1): rustsec_util",
            "Custom License File (1): ring",
            "MPL-2.0 (1): uluru",
            "N/A (1): testing",
        ]
        .contains(&line)
        {
            continue;
        }
        // smoelius: Exception for `idna` dependencies.
        if line
            == "Unicode-3.0 (18): icu_collections, icu_locale_core, icu_normalizer, \
                icu_normalizer_data, icu_properties, icu_properties_data, icu_provider, litemap, \
                potential_utf, tinystr, writeable, yoke, yoke-derive, zerofrom, zerofrom-derive, \
                zerotrie, zerovec, zerovec-derive"
        {
            continue;
        }
        assert!(re.is_match(line), "{line:?} does not match");
    }
}

#[cfg_attr(target_os = "windows", ignore = "node.js is unavailable")]
#[test]
fn markdown_link_check() {
    let tempdir = tempdir().unwrap();

    // smoelius: Pin `markdown-link-check` to version 3.11 until the following issue is resolved:
    // https://github.com/tcort/markdown-link-check/issues/304
    Command::new("npm")
        .args(["install", "markdown-link-check@3.11"])
        .current_dir(&tempdir)
        .assert()
        .success();

    // smoelius: https://github.com/rust-lang/crates.io/issues/788
    let config = concat!(env!("CARGO_MANIFEST_DIR"), "/markdown_link_check.json");

    let cwd = current_dir_wc().unwrap();
    let readme_md = cwd.join("README.md");

    Command::new("npx")
        .args([
            "markdown-link-check",
            "--config",
            config,
            &readme_md.to_string_lossy(),
        ])
        .current_dir(&tempdir)
        .assert()
        .success();
}

#[test]
fn mock_github_lockfile_is_up_to_date() {
    Command::new("cargo")
        .args(["check", "--locked"])
        .current_dir("mock_github")
        .assert()
        .success();
}

#[cfg_attr(target_os = "windows", ignore = "node.js is unavailable")]
#[test]
fn prettier() {
    const ARGS: &[&str] = &[
        "{}/**/*.md",
        "{}/**/*.yml",
        "!{}/target/**",
        "!{}/mock_github/target/**",
    ];

    let cwd = current_dir_wc().unwrap();

    let tempdir = tempdir().unwrap();

    Command::new("npm")
        .args(["install", "prettier"])
        .current_dir(&tempdir)
        .assert()
        .success();

    Command::new("npx")
        .args(["prettier", "--check"])
        .args(ARGS.iter().map(|s| s.replace("{}", &cwd.to_string_lossy())))
        .current_dir(&tempdir)
        .assert()
        .success();
}

#[test]
fn readme_contains_expected_contents() {
    let contents = read_to_string_wc("tests/rustsec_advisories.stdout").unwrap();
    let (_, middle_expected, bottom_expected) = split_at_cut_lines(&contents).unwrap();

    let readme = read_to_string_wc("README.md").unwrap();
    let lines = readme.lines();

    let mut lines = lines.skip_while(|&line| line != "<!-- as-of start -->");
    #[rustfmt::skip] {
        assert_eq!(Some("<!-- as-of start -->"),     lines.next());
        assert_eq!(Some(""),                         lines.next());
        assert_eq!(Some(middle_expected.trim_end()), lines.next());
        assert_eq!(Some(""),                         lines.next());
        assert_eq!(Some("<!-- as-of end -->"),       lines.next());
    };

    let mut lines = lines
        .skip_while(|&line| line != "<!-- not-identified start -->")
        .peekable();
    #[rustfmt::skip] {
        assert_eq!(Some("<!-- not-identified start -->"), lines.next());
        assert_eq!(Some(""),                              lines.next());
    };
    let bottom_actual = lines
        .take_while(|&line| line != "<!-- not-identified end -->")
        .map(|line| format!("{line}\n"))
        .collect::<String>();
    assert_eq!(bottom_expected.to_owned() + "\n", bottom_actual);
}

#[cfg_attr(dylint_lib = "general", allow(non_thread_safe_call_in_test))]
#[cfg_attr(target_os = "windows", ignore = "usage differs from Linux/macOS")]
#[test]
fn readme_contains_usage() {
    let readme = read_to_string_wc("README.md").unwrap();

    let assert = Command::new("cargo")
        .args([
            "run",
            "--bin=cargo-unmaintained",
            "--",
            "unmaintained",
            "--help",
        ])
        .assert();
    let stdout = &assert.get_output().stdout;

    let usage = std::str::from_utf8(stdout)
        .unwrap()
        .split_inclusive('\n')
        .skip(2)
        .collect::<String>();

    assert!(
        readme.contains(&usage),
        "{}",
        SimpleDiff::from_str(&readme, &usage, "left", "right")
    );
}

#[test]
fn readme_reference_links_are_sorted() {
    let re = Regex::new(r"^\[[^\]]*\]:").unwrap();
    let readme = read_to_string_wc("README.md").unwrap();
    let links = readme
        .lines()
        .filter(|line| re.is_match(line))
        .collect::<Vec<_>>();
    let mut links_sorted = links.clone();
    links_sorted.sort_unstable();
    assert_eq!(links_sorted, links);
}

#[test]
fn readme_reference_links_are_used() {
    let re = Regex::new(r"(?m)^(\[[^\]]*\]):").unwrap();
    let readme = read_to_string_wc("README.md").unwrap();
    for captures in re.captures_iter(&readme) {
        assert_eq!(2, captures.len());
        let m = captures.get(1).unwrap();
        assert!(
            readme[..m.start()].contains(m.as_str()),
            "{} is unused",
            m.as_str()
        );
    }
}

#[test]
fn dependencies_are_sorted() {
    for entry in WalkDir::new(".")
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_name() == OsStr::new("Cargo.toml"))
    {
        let path = entry.path();
        let contents = read_to_string_wc(path).unwrap();
        let document = contents.parse::<toml_edit::Document<_>>().unwrap();
        for table_name in ["dependencies", "dev-dependencies", "build-dependencies"] {
            let Some(span) = key_value_pair_span(&document, table_name) else {
                continue;
            };
            assert!(
                key_value_pairs_are_sorted(&document, span),
                "`{table_name}` in `{}` are not sorted",
                path.display()
            );
        }
    }
}

fn key_value_pair_span<S>(
    document: &toml_edit::Document<S>,
    table_name: &str,
) -> Option<Range<usize>> {
    // smoelius: The table might not exist.
    let item = document.get(table_name)?;
    let table = item.as_table().unwrap();
    // smoelius: The table might exist but be empty.
    let (_, last_item) = table.iter().last()?;
    let header_span = table.span().unwrap();
    let last_item_span = last_item.span().unwrap();
    Some(header_span.end..last_item_span.end)
}

fn key_value_pairs_are_sorted<S: AsRef<str>>(
    document: &toml_edit::Document<S>,
    span: Range<usize>,
) -> bool {
    for group in groups(document, span) {
        let pairs = &document.raw()[group]
            .parse::<toml_edit::Document<_>>()
            .unwrap();
        if !pairs.iter().map(|(k, _)| k).is_sorted() {
            return false;
        }
    }
    true
}

fn groups<S: AsRef<str>>(
    document: &toml_edit::Document<S>,
    span: Range<usize>,
) -> Vec<Range<usize>> {
    let group_starts = group_starts(document, &span);
    let mut groups = Vec::with_capacity(group_starts.len() + 1);
    let mut start = span.start;
    for partition in group_starts {
        groups.push(start..partition);
        start = partition;
    }
    groups.push(start..span.end);
    groups
}

/// Find the offsets in `span` that are not newlines, but that are preceded by two (or more)
/// newlines.
fn group_starts<S: AsRef<str>>(
    document: &toml_edit::Document<S>,
    span: &Range<usize>,
) -> Vec<usize> {
    let raw = &document.raw()[span.clone()].as_bytes();
    (2..raw.len())
        .filter(|&i| raw[i - 2] == b'\n' && raw[i - 1] == b'\n' && raw[i] != b'\n')
        .map(|i| span.start + i)
        .collect()
}

#[cfg_attr(target_os = "windows", ignore = "xdg does not work on Windows")]
#[test]
fn supply_chain() {
    supply_chain::check("ci/supply_chain.json");
}
