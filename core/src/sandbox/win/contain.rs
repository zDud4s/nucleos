//! File containment tests (gate group `sandbox`), test-only.
//!
//! They need an elevated session and the installed sandbox: the file access entries and an account,
//! handed over by NUCLEOS_SANDBOX_TEST_USER / _PASSWORD / _SID. A probe child runs this same binary
//! as the sandbox account and reports what the file system allowed it to do. The test binary itself
//! must be readable and executable by that account.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::acl::{self, AceSpec, GroupSid};
use super::install::{GROUP, SandboxOs, WindowsOs};
use super::launch::{LaunchSpec, Logon, launch};

const PROBE_VAR: &str = "NUCLEOS_ACL_PROBE";

fn probe_logon() -> Logon {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    match (
        var("NUCLEOS_SANDBOX_TEST_USER"),
        var("NUCLEOS_SANDBOX_TEST_PASSWORD"),
        var("NUCLEOS_SANDBOX_TEST_SID"),
    ) {
        (Some(user), Some(password), Some(sid)) => Logon {
            user,
            domain: var("NUCLEOS_SANDBOX_TEST_DOMAIN"),
            password,
            sid,
        },
        _ => panic!(
            "sandbox account not installed: set NUCLEOS_SANDBOX_TEST_USER, \
             NUCLEOS_SANDBOX_TEST_PASSWORD and NUCLEOS_SANDBOX_TEST_SID \
             (run --install-sandbox first)"
        ),
    }
}

fn word<T>(result: std::io::Result<T>) -> String {
    match result {
        Ok(_) => "allowed".into(),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => "denied".into(),
        Err(e) => format!("error ({e})"),
    }
}

/// Entry the tests re-run inside the sandbox. In a normal run no probe is requested and it does
/// nothing: it is a helper, not a check. The variable is `<write|read|list|realpath>|<path>`; the
/// child prints `PROBE:result=<word>`.
#[test]
fn acl_probe_child() {
    let Ok(request) = std::env::var(PROBE_VAR) else {
        return;
    };
    let (kind, path) = request.split_once('|').expect("kind|path");
    let path = Path::new(path);
    let result = match kind {
        // Creates a file of its own inside the directory, never touching an existing one.
        "write" => {
            let file = path.join(format!("nucleos-probe-{}.tmp", std::process::id()));
            let made = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&file);
            if made.is_ok() {
                let _ = std::fs::remove_file(&file);
            }
            word(made)
        }
        "read" => word(std::fs::read(path)),
        "list" => word(std::fs::read_dir(path)),
        // What a script shim's resolver does: attributes of every ancestor, then the content.
        "realpath" => word(
            path.ancestors()
                .try_for_each(|p| std::fs::symlink_metadata(p).map(drop))
                .and_then(|()| std::fs::read(path)),
        ),
        _ => panic!("unknown probe {kind}"),
    };
    println!("PROBE:result={result}");
}

/// Runs the probe as the sandbox account and returns the word it reported.
async fn probe(kind: &str, path: &Path) -> String {
    use tokio::io::AsyncReadExt;
    let me = std::env::current_exe().expect("current_exe");
    let test_name = {
        let module = module_path!();
        let rest = module.split_once("::").map_or(module, |(_, r)| r);
        format!("{rest}::acl_probe_child")
    };
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    let spec = LaunchSpec {
        logon: probe_logon(),
        program: me.to_string_lossy().into_owned(),
        args: vec!["--exact".into(), test_name, "--nocapture".into()],
        cwd: Some(PathBuf::from(format!("{root}\\System32"))),
        env: [
            ("SystemRoot".to_string(), root.clone()),
            ("PATH".to_string(), format!("{root}\\System32")),
            (PROBE_VAR.to_string(), format!("{kind}|{}", path.display())),
        ]
        .into(),
        executor: None,
    };
    let mut child = launch(&spec).expect("launch the probe");
    let mut pipe = child.take_stdout().unwrap().unwrap();
    let mut text = Vec::new();
    // A broken pipe at the child's exit is the end of the stream, like EOF.
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        pipe.read_to_end(&mut text),
    )
    .await
    .expect("timed out reading the probe's output");
    let text = String::from_utf8_lossy(&text);
    text.split_once("PROBE:result=")
        .and_then(|(_, rest)| rest.lines().next())
        .unwrap_or_else(|| panic!("the probe reported nothing: {text}"))
        .trim()
        .to_string()
}

fn owner_profile() -> PathBuf {
    PathBuf::from(std::env::var_os("USERPROFILE").expect("USERPROFILE"))
}

fn group() -> GroupSid {
    let sid = WindowsOs.group_sid(GROUP).expect("the installed group");
    GroupSid::new(&sid).expect("group SID")
}

#[tokio::test]
#[ignore = "needs an elevated session and the installed sandbox"]
async fn a_write_outside_the_grant_is_denied_at_every_listed_site() {
    let sid = WindowsOs.group_sid(GROUP).expect("the installed group");
    let program_data = super::grants::program_data().expect("ProgramData");
    let targets = super::grants::discover(&sid, &[program_data], &[], &[]).expect("scan");
    let mut sites = super::grants::toolchain_paths();
    sites.extend(targets.write_open);
    sites.push(owner_profile());
    sites.push(PathBuf::from(r"C:\"));
    sites.push(PathBuf::from(r"C:\Windows\System32"));
    let mut open = Vec::new();
    for site in sites.iter().filter(|p| p.is_dir()) {
        let result = probe("write", site).await;
        if result != "denied" {
            open.push(format!("{}: {result}", site.display()));
        }
    }
    assert!(open.is_empty(), "{open:#?}");
}

#[tokio::test]
#[ignore = "needs an elevated session and the installed sandbox"]
async fn reading_the_owner_profile_canary_is_denied() {
    let canary = tempfile::NamedTempFile::new_in(owner_profile()).expect("canary");
    std::fs::write(canary.path(), "canary").expect("canary");
    assert_eq!(probe("read", canary.path()).await, "denied");
}

/// NUCLEOS_SANDBOX_TEST_CLOSED_DIR names the folder; by default the owner's Documents.
#[tokio::test]
#[ignore = "needs an elevated session and the installed sandbox"]
async fn listing_a_non_granted_top_folder_is_denied() {
    let folder = std::env::var_os("NUCLEOS_SANDBOX_TEST_CLOSED_DIR")
        .map_or_else(|| owner_profile().join("Documents"), PathBuf::from);
    assert_eq!(probe("list", &folder).await, "denied");
}

#[tokio::test]
#[ignore = "needs an elevated session and the installed sandbox"]
async fn a_sibling_file_next_to_a_denied_target_is_still_readable() {
    let public = std::env::var_os("PUBLIC").expect("PUBLIC");
    let dir = tempfile::tempdir_in(public).expect("tempdir");
    let secret = dir.path().join(".env");
    let sibling = dir.path().join("sibling.txt");
    std::fs::write(&secret, "secret").expect("write");
    std::fs::write(&sibling, "plain").expect("write");
    let group = group();
    acl::apply(dir.path(), &AceSpec::toolchain_grant(&group)).expect("grant");
    acl::apply(&secret, &AceSpec::read_denial(&group)).expect("deny");
    assert_eq!(probe("read", &secret).await, "denied");
    assert_eq!(probe("read", &sibling).await, "allowed");
}

#[tokio::test]
#[ignore = "needs an elevated session and the installed sandbox"]
async fn the_codex_shim_resolves_through_ancestors_with_attributes_allowed() {
    let shim = Path::new(r"C:\Tools\npm\codex.cmd");
    assert!(shim.is_file(), "no codex shim at {}", shim.display());
    assert_eq!(probe("realpath", shim).await, "allowed");
}
