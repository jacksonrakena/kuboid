use std::fs;
use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::fixtures::{add_cluster, config_name, config_name_unpadded, flat_registry, kitt_home, legacy_registry};

fn grant(level: &str, namespace: &str) -> Grant {
    Grant { access_level: level.into(), namespace: namespace.into() }
}

#[test]
fn config_names_decode_with_and_without_padding() {
    // The four names quoted in the KITT research report.
    assert_eq!(decode_config_name("config-cmVhZCxkZWZhdWx0"), Some(grant("read", "default")));
    assert_eq!(decode_config_name("config-YWRtaW4sZGVmYXVsdA=="), Some(grant("admin", "default")));
    assert_eq!(decode_config_name("config-bG9jYWwsZGVmYXVsdA=="), Some(grant("local", "default")));
    assert_eq!(decode_config_name("config-ZGV2cm8sZGVmYXVsdA=="), Some(grant("devro", "default")));
    // Unpadded spellings of names that need one or two `=`.
    assert_eq!(decode_config_name("config-YWRtaW4sZGVmYXVsdA"), Some(grant("admin", "default")));
    for (level, namespace) in [
        ("read", "kube-system"),
        ("argo", "kube-system"),
        ("istio-admin", "istio-system"),
        ("r", "a"),
        ("read", "team_a.b"),
    ] {
        let expected = Some(grant(level, namespace));
        assert_eq!(decode_config_name(&config_name(level, namespace)), expected);
        assert_eq!(decode_config_name(&config_name_unpadded(level, namespace)), expected);
    }
}

#[test]
fn undecodable_config_names_are_rejected() {
    for name in [
        "config-",
        "config-!!!!",
        "config-cmVhZA==",             // "read" (no comma)
        "config-cmVhZCw=",             // "read," (empty namespace)
        "config-LGRlZmF1bHQ=",         // ",default" (empty level)
        "config-LS1mb3JjZSxkZWZhdWx0", // "--force,default" (flag-like level)
        "config-cmVhZCxhIGI=",         // "read,a b"
        "config-/w==",                 // not UTF-8
        "registry",
        "cmVhZCxkZWZhdWx0",
        "config-MTAxNTYsenNo.bak",
    ] {
        assert_eq!(decode_config_name(name), None, "{name}");
    }
}

#[test]
fn both_registry_schemas_are_parsed_and_sorted() {
    let home = kitt_home();
    let snapshot = scan(home.path()).expect("scan");
    assert_eq!(snapshot.skipped, 0);

    // customer, then dev < stg < prod, then name.
    let names: Vec<&str> = snapshot.clusters.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "apollo-dev-apse2-2jzg",
            "apollo-dev-usc1-pd03",
            "apollo-stg-use1-788h",
            "apollo-prod-usw2-bhdw",
            "search-dev-apse2-pzm7"
        ]
    );

    let flat = snapshot.find("2jzg").expect("new-schema cluster");
    assert_eq!(
        *flat,
        KittCluster {
            uid: "2jzg".into(),
            name: "apollo-dev-apse2-2jzg".into(),
            customer: "apollo".into(),
            environment: "dev".into(),
            region: "apse2".into(),
            cloud_provider: "aws".into(),
            cloud_region: "ap-southeast-2".into(),
            cell: String::new(),
            grants: vec![grant("read", "default"), grant("admin", "default"), grant("local", "default")],
        }
    );

    let gcp = snapshot.find("pd03").expect("gcp cluster");
    assert_eq!(
        (gcp.cloud_provider.as_str(), gcp.cloud_region.as_str(), gcp.cell.as_str()),
        ("gcp", "us-central1", "cdp-pd0")
    );
    assert_eq!(gcp.namespaces("read"), ["default", "kube-system"]);

    let legacy = snapshot.find("788h").expect("old-schema cluster");
    assert_eq!(legacy.name, "apollo-stg-use1-788h");
    assert_eq!((legacy.cloud_provider.as_str(), legacy.cloud_region.as_str()), ("aws", "us-east-1"));
    assert_eq!(
        (legacy.customer.as_str(), legacy.environment.as_str(), legacy.region.as_str()),
        ("apollo", "stg", "use1")
    );
    assert_eq!(legacy.access_levels(), ["read", "admin"]);
}

#[test]
fn entries_carry_everything_the_picker_shows_and_searches() {
    let home = kitt_home();
    let snapshot = scan(home.path()).expect("scan");

    let entry = snapshot.find("bhdw").expect("cluster").to_entry();
    assert_eq!(&*entry.id, "bhdw");
    assert_eq!(&*entry.title, "apollo-prod-usw2-bhdw");
    // bhdw is cached with read and devro: only the level Kuboid uses is shown.
    assert_eq!(&*entry.subtitle, "aws · us-west-2 · read");
    assert_eq!(&*entry.group, "apollo / prod");
    assert_eq!(entry.tags.iter().map(|tag| &**tag).collect::<Vec<_>>(), ["prod", "aws"]);

    let entry = snapshot.find("pd03").expect("cluster").to_entry();
    assert_eq!(&*entry.subtitle, "gcp · us-central1 · read");
    for needle in ["apollo-dev-usc1-pd03", "pd03", "apollo", "dev", "usc1", "us-central1", "gcp", "cdp-pd0", "read"] {
        assert!(
            entry.search_text.split(' ').any(|word| word == needle),
            "{needle} missing from {:?}",
            entry.search_text
        );
    }
    assert_eq!(*entry.search_text, entry.search_text.to_lowercase());
}

#[test]
fn entries_never_show_or_match_levels_kuboid_does_not_use() {
    let home = kitt_home();
    let name = "apollo-dev-apse2-kn9k";
    add_cluster(
        home.path(),
        name,
        &flat_registry(name, "aws", "ap-southeast-2", ""),
        &[("admin", "default"), ("local", "default"), ("devro", "default")],
    );
    let snapshot = scan(home.path()).expect("scan");

    // 2jzg is cached with read, admin and local.
    let entry = snapshot.find("2jzg").expect("cluster").to_entry();
    assert!(entry.subtitle.ends_with(" · read"), "{}", entry.subtitle);
    // kn9k has grants, but none Kuboid may use.
    let denied_only = snapshot.find("kn9k").expect("cluster").to_entry();
    assert_eq!(&*denied_only.subtitle, "aws · ap-southeast-2 · no read access");

    for cluster in &snapshot.clusters {
        for entry in [cluster.to_entry(), cluster.to_entry_with(&AccessPolicy::parse(Some("admin,local,devro")))] {
            for level in ["admin", "local", "devro"] {
                assert!(!entry.subtitle.contains(level), "{level} in subtitle {:?}", entry.subtitle);
                assert!(
                    !entry.search_text.split(' ').any(|word| word == level),
                    "{level} searchable in {:?}",
                    entry.search_text
                );
            }
        }
    }
}

#[test]
fn garbage_is_skipped_and_counted() {
    let home = kitt_home();
    let path = home.path();
    let good = flat_registry("apollo-dev-apse2-kn9k", "aws", "ap-southeast-2", "");

    // 1: not JSON. 2: JSON of neither schema. 3: JSON array. 4: no registry file at all.
    add_cluster(path, "apollo-dev-apse2-bad1", "certainly not json", &[("read", "default")]);
    add_cluster(path, "apollo-dev-apse2-bad2", r#"{"hello":"world"}"#, &[("read", "default")]);
    add_cluster(path, "apollo-dev-apse2-bad3", "[]", &[]);
    fs::remove_file(add_cluster(path, "apollo-dev-apse2-bad4", "", &[]).join("registry")).expect("remove registry");
    // 5: a directory name that is not an identifier.
    fs::create_dir_all(path.join("cache/clusters/apollo/dev/apse2/not a uid")).expect("mkdir");
    // 6 + 7: undecodable config names next to a valid cluster (which is kept).
    let kept = add_cluster(path, "apollo-dev-apse2-kn9k", &good, &[("read", "default")]);
    fs::write(kept.join("config-%%%"), "").expect("write");
    fs::write(kept.join("config-cmVhZA=="), "").expect("write");
    // Not counted: stray files, unrelated file names, and a directory posing as a config.
    fs::write(path.join("cache/clusters/.DS_Store"), "").expect("write");
    fs::write(path.join("cache/clusters/apollo/dev/README"), "").expect("write");
    fs::write(kept.join("notes.txt"), "").expect("write");
    fs::create_dir(kept.join(config_name("admin", "default"))).expect("mkdir");

    let snapshot = scan(path).expect("scan");
    assert_eq!(snapshot.skipped, 7);
    assert_eq!(snapshot.clusters.len(), 6);
    assert_eq!(snapshot.find("kn9k").expect("kept").grants, [grant("read", "default")]);
    for uid in ["bad1", "bad2", "bad3", "bad4"] {
        assert!(snapshot.find(uid).is_none(), "{uid}");
    }
}

#[test]
fn a_record_with_unexpected_field_types_still_lists_the_cluster() {
    let home = tempfile::tempdir().expect("temp dir");
    // Wrong types everywhere and a name that belongs to another cluster.
    let record = r#"{"auth":{"name":42},"cluster":{"name":"apollo-dev-apse2-zzzz","cell":["x"]},"cloud":{"provider":"AWS","aws":"n/a"}}"#;
    add_cluster(home.path(), "apollo-dev-apse2-tkq2", record, &[("read", "default")]);
    let snapshot = scan(home.path()).expect("scan");
    let cluster = snapshot.find("tkq2").expect("cluster");
    // The name falls back to the cache layout, the region to the short code.
    assert_eq!(cluster.name, "apollo-dev-apse2-tkq2");
    assert_eq!(
        (cluster.cloud_provider.as_str(), cluster.cloud_region.as_str(), cluster.cell.as_str()),
        ("aws", "apse2", "")
    );
}

#[test]
fn unknown_environments_sort_after_prod() {
    let home = tempfile::tempdir().expect("temp dir");
    for name in
        ["zeta-prod-use1-aaaa", "zeta-sbx-use1-bbbb", "zeta-stg-use1-cccc", "zeta-dev-use1-dddd", "zeta-dev-use1-aaab"]
    {
        add_cluster(home.path(), name, &legacy_registry(name, "aws", "us-east-1"), &[]);
    }
    let snapshot = scan(home.path()).expect("scan");
    let names: Vec<&str> = snapshot.clusters.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        ["zeta-dev-use1-aaab", "zeta-dev-use1-dddd", "zeta-stg-use1-cccc", "zeta-prod-use1-aaaa", "zeta-sbx-use1-bbbb"]
    );
    assert_eq!(&*snapshot.clusters[0].to_entry().subtitle, "aws · us-east-1 · no read access");
}

/// The cached kubeconfigs can contain tokens: their names are enough, so they are never opened.
#[test]
fn config_files_are_never_read() {
    let home = tempfile::tempdir().expect("temp dir");
    let dir = add_cluster(
        home.path(),
        "apollo-dev-apse2-qgcg",
        &flat_registry("apollo-dev-apse2-qgcg", "aws", "ap-southeast-2", ""),
        &[("read", "default")],
    );
    fs::set_permissions(dir.join(config_name("read", "default")), fs::Permissions::from_mode(0o000)).expect("chmod");
    let snapshot = scan(home.path()).expect("scan");
    assert_eq!(snapshot.find("qgcg").expect("cluster").grants, [grant("read", "default")]);
    assert_eq!(snapshot.skipped, 0);
}

#[test]
fn a_missing_cache_is_empty_not_an_error() {
    let home = tempfile::tempdir().expect("temp dir");
    assert_eq!(scan(home.path()).expect("scan"), Snapshot::default());
    assert_eq!(scan(&home.path().join("does/not/exist")).expect("scan"), Snapshot::default());
}

#[tokio::test]
async fn the_snapshot_is_cached_until_refreshed() {
    let home = kitt_home();
    let registry = Registry::new(Some(home.path().to_owned()));
    assert_eq!(registry.snapshot().await.expect("snapshot").clusters.len(), 5);

    let name = "apollo-dev-usw2-mpzw";
    add_cluster(home.path(), name, &flat_registry(name, "aws", "us-west-2", ""), &[("read", "default")]);
    assert_eq!(registry.snapshot().await.expect("snapshot").clusters.len(), 5, "no implicit rescan");
    assert_eq!(registry.refresh().await.expect("refresh").clusters.len(), 6);
    assert_eq!(registry.snapshot().await.expect("snapshot").clusters.len(), 6);

    assert_eq!(*Registry::new(None).snapshot().await.expect("snapshot"), Snapshot::default());
}
