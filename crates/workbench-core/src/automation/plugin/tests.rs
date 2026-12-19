use super::*;
use crate::automation::script::ScriptOutput;
use sha2::{Digest, Sha256};
use std::io::{Cursor, Write};
use std::path::PathBuf;
use zip::{ZipWriter, write::SimpleFileOptions};

const ID: &str = "add-request-id-header";
const KEYS: &str = "highlight-api-keys";

fn examples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/automation/plugin/examples")
}
fn package(id: &str) -> Package {
    Package::from_path(examples().join(id)).unwrap()
}
fn manager() -> PluginManager {
    PluginManager::new(Version::new(1, 0, 0), false)
}
fn request() -> ParsedRequest {
    ParsedRequest::parse(b"GET /?api_key=secret HTTP/1.1\r\n\r\n").unwrap()
}
fn enabled(id: &str) -> PluginManager {
    let mut m = manager();
    m.install_path(examples().join(id)).unwrap();
    m.enable(id, package(id).manifest.capabilities).unwrap();
    m
}
fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut w = ZipWriter::new(Cursor::new(vec![]));
    for (name, data) in files {
        w.start_file(name, SimpleFileOptions::default()).unwrap();
        w.write_all(data).unwrap();
    }
    w.finish().unwrap().into_inner()
}
fn zipped(p: &Package) -> Vec<u8> {
    archive(&[
        ("manifest.json", &serde_json::to_vec(&p.manifest).unwrap()),
        ("main.rhai", p.sources["main.rhai"].as_bytes()),
    ])
}

#[test]
fn example_hook_requires_grants_and_disable_revokes() {
    let mut m = manager();
    m.install_path(examples().join(ID)).unwrap();
    assert!(m.install(package(ID)).is_err());
    assert_eq!(m.actions(ID).count(), 0);
    assert!(
        m.enable(ID, Grants::from([Capability::ReadTraffic]))
            .is_err()
    );
    m.enable(ID, package(ID).manifest.capabilities).unwrap();
    assert_eq!(m.actions(ID).next().unwrap().kind, ActionKind::Hook);
    let mut req = request();
    m.invoke(ID, "request", Some(&mut req), None).unwrap();
    assert_eq!(req.headers.get("x-request-id").unwrap().len(), 64);
    req.headers.set("X-Request-ID", "existing");
    m.invoke(ID, "request", Some(&mut req), None).unwrap();
    assert_eq!(req.headers.get("x-request-id"), Some("existing"));
    m.disable(ID).unwrap();
    assert!(m.installed().next().unwrap().2.is_empty());
    assert!(m.invoke(ID, "request", Some(&mut req), None).is_err());
    m.uninstall(ID).unwrap();
    assert_eq!(m.installed().count(), 0);
}

#[test]
fn example_command_redacts_and_does_not_mutate() {
    let mut m = enabled(KEYS);
    assert_eq!(m.actions(KEYS).next().unwrap().kind, ActionKind::Command);
    let mut req = request();
    let result = m
        .invoke(KEYS, "Check for API key", Some(&mut req), None)
        .unwrap();
    assert!(matches!(&result.result.output,ScriptOutput::Notes(n) if n.len()==1));
    assert!(!serde_json::to_string(&result).unwrap().contains("secret"));
    assert_eq!(req, request());
}

#[test]
fn safe_mode_survives_restore_without_evaluating_entries() {
    let m = enabled(KEYS);
    let state: PluginState =
        serde_json::from_slice(&serde_json::to_vec(&m.snapshot()).unwrap()).unwrap();
    let mut restored = PluginManager::restore(m.app_version.clone(), true, state.clone()).unwrap();
    assert!(restored.safe_mode());
    assert!(
        restored
            .invoke(KEYS, "Check for API key", None, None)
            .is_err()
    );
    assert!(
        restored
            .enable(KEYS, package(KEYS).manifest.capabilities)
            .is_err()
    );
    restored.set_safe_mode(false).unwrap();
    assert_eq!(restored.actions(KEYS).count(), 1);
    restored.set_safe_mode(true).unwrap();
    assert_eq!(restored.actions(KEYS).count(), 0);
    let mut broken = state;
    broken
        .0
        .get_mut(KEYS)
        .unwrap()
        .current
        .sources
        .insert("main.rhai".into(), "throw 42;".into());
    let mut recovered = PluginManager::restore(m.app_version, true, broken).unwrap();
    assert!(recovered.set_safe_mode(false).is_err());
    assert!(recovered.safe_mode());
    recovered.uninstall(KEYS).unwrap();
    recovered.set_safe_mode(false).unwrap();
}

#[test]
fn rejects_metadata_traversal_unknown_capabilities_and_incompatibility() {
    let p = package(ID);
    for (key, value) in [
        ("id", "../bad"),
        ("author", " "),
        ("version", "1"),
        ("version", "1.2.3.4"),
        ("name", ""),
        ("min_app_version", "9.0.0"),
    ] {
        let mut v = serde_json::to_value(&p.manifest).unwrap();
        v[key] = value.into();
        let data = archive(&[
            ("manifest.json", &serde_json::to_vec(&v).unwrap()),
            ("main.rhai", p.sources["main.rhai"].as_bytes()),
        ]);
        assert!(
            Package::from_zip(&data)
                .and_then(|pkg| manager().install(pkg))
                .is_err(),
            "{key}"
        );
    }
    let mut v = serde_json::to_value(&p.manifest).unwrap();
    v["capabilities"] = serde_json::json!(["filesystem"]);
    assert!(serde_json::from_value::<Manifest>(v).is_err());
    let mut bad = p;
    bad.manifest.entries = vec!["../main.rhai".into()];
    assert!(bad.manifest.validate().is_err());
}

#[test]
fn rejects_unsafe_or_oversized_zip_members_and_corruption() {
    let p = package(ID);
    let manifest = serde_json::to_vec(&p.manifest).unwrap();
    let entries = [
        ("manifest.json", manifest.as_slice()),
        ("main.rhai", b"123"),
        ("../x", b"x"),
    ];
    assert!(Package::from_zip(&archive(&entries)).is_err());
    let big = vec![b'a'; script::MAX_SOURCE + 1];
    assert!(
        Package::from_zip(&archive(&[
            ("manifest.json", &manifest),
            ("main.rhai", &big)
        ]))
        .is_err()
    );
    assert!(Package::from_zip(b"bad").is_err());
}

#[test]
fn rejects_unauthorized_registration_and_invalid_handlers() {
    let mut p = package(ID);
    p.manifest.capabilities.remove(&Capability::ModifyTraffic);
    assert!(manager().install(p).is_err());
    let mut p = package(KEYS);
    p.manifest.capabilities.remove(&Capability::UiCommands);
    assert!(manager().install(p).is_err());
    for src in [
        "loop {}",
        r#"register_hook("x","filter","let");"#,
        r#"register_hook("x","filter","true");register_hook("x","filter","true");"#,
        r#"register_hook("x","native","true");"#,
        "42",
    ] {
        let mut p = package(ID);
        p.sources.insert("main.rhai".into(), src.into());
        assert!(manager().install(p).is_err(), "{src}");
    }
}

#[test]
fn commands_without_read_grant_cannot_see_traffic() {
    let mut p = package(KEYS);
    p.manifest.capabilities.remove(&Capability::ReadTraffic);
    let grants = p.manifest.capabilities.clone();
    let mut m = manager();
    m.install(p).unwrap();
    m.enable(KEYS, grants).unwrap();
    assert!(
        m.invoke(KEYS, "Check for API key", Some(&mut request()), None)
            .is_err()
    );
}

#[test]
fn updates_are_atomic_require_consent_and_can_roll_back() {
    let mut m = enabled(ID);
    let mut next = package(ID);
    assert!(m.update(ID, next.clone(), None).is_err());
    next.manifest.version = Version::new(2, 0, 0);
    next.manifest.capabilities.insert(Capability::Storage);
    assert!(m.update(ID, next.clone(), None).is_err());
    let approval = Some(next.manifest.capabilities.clone());
    let mut invalid = next.clone();
    invalid
        .sources
        .insert("main.rhai".into(), "throw 1;".into());
    assert!(m.update(ID, invalid, approval.clone()).is_err());
    let mut imposter = next.clone();
    imposter.manifest.author = "Changed".into();
    assert!(m.update(ID, imposter, approval.clone()).is_err());
    assert_eq!(m.installed().next().unwrap().0.version.major, 1);
    m.invoke(ID, "request", Some(&mut request()), None).unwrap();
    m.update(ID, next, approval).unwrap();
    assert_eq!(m.installed().next().unwrap().0.version.major, 2);
    m.rollback(ID).unwrap();
    let (manifest, active, grants) = m.installed().next().unwrap();
    assert_eq!(manifest.version.major, 1);
    assert!(active);
    assert!(!grants.contains(&Capability::Storage));
    assert!(m.rollback(ID).is_err());
}

#[test]
fn rollback_never_resurrects_privileges() {
    let mut m = enabled(ID);
    let mut next = package(ID);
    next.manifest.version = Version::new(2, 0, 0);
    next.manifest
        .capabilities
        .remove(&Capability::ModifyTraffic);
    next.sources.insert(
        "main.rhai".into(),
        r#"register_hook("check","filter","true");"#.into(),
    );
    m.update(ID, next, None).unwrap();
    m.rollback(ID).unwrap();
    assert_eq!(m.actions(ID).count(), 0);
    assert!(!m.installed().next().unwrap().1);
}

#[test]
fn catalog_verifies_download_before_registration() {
    let p = package(KEYS);
    let bytes = zipped(&p);
    let json = serde_json::json!({"packages":[{"id":KEYS,"version":"1.0.0","url":"https://example.test/keys.zip","sha256":hex::encode(Sha256::digest(&bytes))}]});
    let mut item = Catalog::from_json(&json.to_string())
        .unwrap()
        .packages
        .remove(0);
    assert!(
        item.verified_zip(b"bad bytes")
            .unwrap_err()
            .contains("SHA-256")
    );
    let mut m = manager();
    m.install(item.verified_zip(&bytes).unwrap()).unwrap();
    item.id = ID.into();
    assert!(item.verified_zip(&bytes).is_err());
    item.url = Some("file:///bad".into());
    assert!(item.verified_zip(&bytes).is_err());
}

#[test]
fn catalog_installs_local_directory_and_rejects_bad_digest_and_path() {
    let mut item = CatalogEntry {
        id: ID.into(),
        version: Version::new(1, 0, 0),
        path: Some(ID.into()),
        url: None,
        sha256: package(ID).directory_sha256().unwrap(),
    };
    let mut m = manager();
    item.install(&mut m, &examples()).unwrap();
    assert_eq!(m.installed().count(), 1);
    item.sha256 = "0".repeat(64);
    assert!(
        item.verified_path(&examples())
            .unwrap_err()
            .contains("SHA-256")
    );
    item.path = Some("../bad".into());
    assert!(item.verified_path(&examples()).is_err());
}

#[test]
fn plugin_effects_are_grant_scoped_atomic_and_persistent() {
    let mut pkg = package(ID);
    pkg.manifest
        .capabilities
        .extend([Capability::Storage, Capability::SendRequests]);
    pkg.sources.insert(
        "main.rhai".into(),
        r#"
        register_hook("write", "filter", `storage_set("key","saved"); queue_request(); true`);
        register_hook("fail", "filter", `storage_set("key","wrong"); queue_request(); throw 1;`);
        register_hook("read", "filter", `storage_get("key")=="saved"`);
    "#
        .into(),
    );
    let mut m = manager();
    let grants = pkg.manifest.capabilities.clone();
    m.install(pkg.clone()).unwrap();
    m.enable(ID, grants).unwrap();
    let mut req = request();
    assert!(
        m.invoke(ID, "write", Some(&mut req), None)
            .unwrap()
            .send_requested
    );
    assert!(m.invoke(ID, "fail", Some(&mut req), None).is_err());
    let mut m = PluginManager::restore(m.app_version.clone(), false, m.snapshot()).unwrap();
    let read = m.invoke(ID, "read", Some(&mut req), None).unwrap();
    assert_eq!(read.result.output, ScriptOutput::Filter(true));
    assert!(!read.send_requested);
    pkg.manifest.version = Version::new(2, 0, 0);
    pkg.manifest.capabilities.remove(&Capability::SendRequests);
    m.update(ID, pkg.clone(), None).unwrap();
    assert!(m.invoke(ID, "write", Some(&mut req), None).is_err());
    pkg.manifest.version = Version::new(3, 0, 0);
    pkg.manifest.capabilities.remove(&Capability::Storage);
    m.update(ID, pkg, None).unwrap();
    assert!(m.invoke(ID, "read", Some(&mut req), None).is_err());
}
