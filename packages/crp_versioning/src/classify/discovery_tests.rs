//! Released-content acquisition tests without full Cargo workspace classification.

#[cfg(test)]
use std::assert_matches;
use std::slice;

use crp_workspace::git::testing::tree_entry;

use super::*;

#[test]
fn declared_resources_keep_the_first_archive_path_claim() {
    let mut released = HashMap::from([("README.md".to_string(), "pkg/README.md".to_string())]);
    let resources = BTreeMap::from([
        ("README.md".to_string(), "shared/README.md".to_string()),
        ("LICENSE".to_string(), "shared/LICENSE".to_string()),
    ]);
    add_resources(&mut released, resources.iter());
    assert_eq!(
        released,
        HashMap::from([
            ("README.md".to_string(), "pkg/README.md".to_string()),
            ("LICENSE".to_string(), "shared/LICENSE".to_string()),
        ])
    );
}

#[test]
fn expanded_children_preserve_recorded_case() {
    let paths = [
        "shared/Real/a.txt".to_string(),
        "shared/real/link".to_string(),
        "shared/REAL/nested/file".to_string(),
    ];
    assert_eq!(
        direct_tracked_children(&paths, "shared/Real", &[], PathCase::Insensitive),
        BTreeSet::from([
            "shared/Real/a.txt".to_string(),
            "shared/real/link".to_string(),
            "shared/REAL/nested".to_string(),
        ])
    );
}

#[test]
fn relative_symlink_targets_are_normalized_inside_the_workspace() {
    assert_eq!(
        resolve_symlink_target(
            "pkg",
            "workspace/pkg/link",
            "workspace/pkg/link",
            "../shared/./file",
            "workspace",
            PathCase::Sensitive,
        )
        .unwrap(),
        "workspace/shared/file"
    );
    assert_eq!(
        resolve_symlink_target(
            "pkg",
            "pkg/link",
            "pkg/link",
            "target",
            "",
            PathCase::Sensitive,
        )
        .unwrap(),
        "pkg/target"
    );
}

#[test]
fn unsafe_symlink_target_shapes_have_distinct_conditions() {
    let absolute = resolve_symlink_target(
        "pkg",
        "workspace/pkg/link",
        "workspace/pkg/link",
        "/outside",
        "workspace",
        PathCase::Sensitive,
    )
    .unwrap_err();
    assert!(
        absolute
            .find_source::<AbsoluteSymlinkTargetError>()
            .is_some()
    );
    let escaping = resolve_symlink_target(
        "pkg",
        "workspace/pkg/link",
        "workspace/pkg/link",
        "../../outside",
        "workspace",
        PathCase::Sensitive,
    )
    .unwrap_err();
    assert!(
        escaping
            .find_source::<EscapingSymlinkTargetError>()
            .is_some()
    );
    let nonportable = resolve_symlink_target(
        "pkg",
        "workspace/pkg/link",
        "workspace/pkg/link",
        r"..\shared",
        "workspace",
        PathCase::Sensitive,
    )
    .unwrap_err();
    assert!(
        nonportable
            .find_source::<NonPortableSymlinkTargetError>()
            .is_some()
    );
    for target in ["missing/../target", "target/", "target/."] {
        let noncanonical = resolve_symlink_target(
            "pkg",
            "workspace/pkg/link",
            "workspace/pkg/link",
            target,
            "workspace",
            PathCase::Sensitive,
        )
        .unwrap_err();
        assert!(
            noncanonical
                .find_source::<NonCanonicalSymlinkTargetError>()
                .is_some()
        );
    }
}

#[test]
fn optional_reads_separate_absence_from_failures_at_each_acquisition() {
    let path = Path::new("Cargo.lock");
    for kind in [io::ErrorKind::NotFound, io::ErrorKind::PermissionDenied] {
        let result = read_optional_bytes_with(path, "pkg", "Cargo.lock", Err(kind.into()), || {
            panic!("metadata rejection must precede reading")
        });
        if kind == io::ErrorKind::NotFound {
            assert_eq!(result.unwrap(), None);
        } else {
            assert!(result.unwrap_err().find_source::<ReadFileError>().is_some());
        }
        let result =
            read_optional_bytes_with(path, "pkg", "Cargo.lock", Ok(false), || Err(kind.into()));
        if kind == io::ErrorKind::NotFound {
            assert_eq!(result.unwrap(), None);
        } else {
            assert!(result.unwrap_err().find_source::<ReadFileError>().is_some());
        }
    }
    let error = read_optional_bytes_with(path, "pkg", "Cargo.lock", Ok(true), || {
        panic!("a symbolic link must not be read")
    })
    .unwrap_err();
    assert!(error.find_source::<SymlinkInputError>().is_some());
    assert_eq!(
        read_optional_bytes_with(path, "pkg", "Cargo.lock", Ok(false), || Ok(vec![])).unwrap(),
        Some(vec![])
    );
    assert_eq!(
        read_optional_bytes_with(
            path,
            "pkg",
            "Cargo.lock",
            Ok(false),
            || Ok(b"lock".to_vec())
        )
        .unwrap(),
        Some(b"lock".to_vec())
    );
}

#[test]
fn file_observations_preserve_presence_and_propagate_operational_failures() {
    let root = Path::new("repository");
    let paths = vec!["pkg/file".to_owned()];
    for missing in [false, true] {
        let present = present_in_work_tree_with(root, &paths, |path| {
            assert_eq!(path, root.join("pkg/file"));
            if missing {
                Err(io::ErrorKind::NotFound.into())
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(present, if missing { vec![] } else { paths.clone() });
    }
    assert!(
        present_in_work_tree_with(
            root,
            &paths,
            |_| Err(io::ErrorKind::PermissionDenied.into())
        )
        .unwrap_err()
        .find_source::<ReadFileError>()
        .is_some()
    );
}

#[test]
fn work_tree_link_text_normalizes_native_separators_and_preserves_placeholder_bytes() {
    assert_eq!(
        work_tree_link_text(
            "pkg",
            "pkg/link",
            WorkTreeSymlinkTarget::Placeholder(b"../shared".to_vec()),
        )
        .unwrap(),
        "../shared"
    );
    let invalid = work_tree_link_text(
        "pkg",
        "pkg/link",
        WorkTreeSymlinkTarget::Placeholder(vec![0xff]),
    )
    .unwrap_err();
    assert!(
        invalid
            .find_source::<SymlinkTargetEncodingError>()
            .is_some()
    );
}

#[test]
fn acquired_diff_absent_at_both_ends() {
    check_acquired_diff(false, false);
}

#[test]
fn acquired_diff_added() {
    check_acquired_diff(false, true);
}

#[test]
fn acquired_diff_deleted() {
    check_acquired_diff(true, false);
}

#[test]
fn acquired_diff_present_at_both_ends() {
    check_acquired_diff(true, true);
}

fn check_acquired_diff(old_present: bool, new_present: bool) {
    for old_executable in [false, true] {
        for new_executable in [false, true] {
            for same_content in [false, true] {
                let anchor = if old_present {
                    HashMap::from([(
                        "file".into(),
                        ReleasedFileIdentity {
                            id: "old-id".into(),
                            executable: old_executable,
                        },
                    )])
                } else {
                    HashMap::new()
                };
                let new_id = if same_content { "old-id" } else { "new-id" };
                let work = if new_present {
                    HashMap::from([(
                        "file".into(),
                        ReleasedFileIdentity {
                            id: new_id.into(),
                            executable: new_executable,
                        },
                    )])
                } else {
                    HashMap::new()
                };
                let content_changed = old_present != new_present || (old_present && !same_content);
                let mode_changed = old_present && new_present && old_executable != new_executable;
                let identified = PackageDiff {
                    anchor: &anchor,
                    work: &work,
                }
                .identify();
                let expected_ids: Vec<_> = if content_changed {
                    [
                        old_present.then_some("old-id"),
                        new_present.then_some(new_id),
                    ]
                    .into_iter()
                    .flatten()
                    .collect()
                } else {
                    Vec::new()
                };
                assert_eq!(identified.blob_ids(), expected_ids);
                let (changes, patch, stat) = identified
                    .render(|id| {
                        assert!(content_changed);
                        if old_present && id == "old-id" {
                            Ok(Rc::new(b"old\n".to_vec()))
                        } else {
                            assert!(new_present);
                            assert_eq!(id, new_id);
                            Ok(Rc::new(b"new\n".to_vec()))
                        }
                    })
                    .unwrap();
                let changed = content_changed || mode_changed;
                assert_eq!(changes.len(), usize::from(changed));
                assert_eq!(stat.files, usize::from(changed));
                assert_eq!(patch.contains("old mode "), mode_changed);
                if changed {
                    let kind = match (old_present, new_present) {
                        (false, true) => "added",
                        (true, false) => "deleted",
                        _ => "modified",
                    };
                    assert_matches!(changes.first().unwrap(), ChangedItem::Package { path, change } if path == "file" && change == kind
                    );
                } else {
                    assert_eq!(patch, "");
                }
                assert_eq!(stat.insertions, usize::from(content_changed && new_present));
                assert_eq!(stat.deletions, usize::from(content_changed && old_present));
                if old_present && new_present && !same_content {
                    assert!(patch.lines().any(|line| line == "-old"));
                    assert!(patch.lines().any(|line| line == "+new"));
                }
            }
        }
    }
}

#[test]
fn ordered_blob_requests_share_payloads_without_changing_render_order() {
    let entries = [
        ("added", None, Some("shared")),
        ("changed", Some("old"), Some("shared")),
        ("deleted", Some("old"), None),
        ("mode-only", Some("unchanged"), Some("unchanged")),
    ]
    .map(|(path, old_id, new_id)| ChangedFile {
        path,
        old_id,
        new_id,
        old_mode: tree_mode(false),
        new_mode: tree_mode(true),
        mode_change: (path == "mode-only").then_some((tree_mode(false), tree_mode(true))),
    });
    let identified = IdentifiedDiff {
        entries: entries.into(),
    };
    let ids = identified.blob_ids();
    assert_eq!(ids, ["shared", "old", "shared", "old"]);
    let mut reader = BlobReader::new(&ids, BLOB_BATCH_BYTES, |requested| {
        assert_eq!(requested, ["shared", "old"]);
        Ok(vec![b"new\n".len(), b"old\n".len()])
    })
    .unwrap();
    let mut acquisitions = Vec::new();
    let mut reads = Vec::new();
    let (changed, patch, stat) = identified
        .render(|id| {
            reads.push(id.to_owned());
            reader.read(id, |requested| {
                acquisitions.push(
                    requested
                        .iter()
                        .map(|id| (*id).to_owned())
                        .collect::<Vec<_>>(),
                );
                Ok(vec![b"new\n".to_vec(), b"old\n".to_vec()])
            })
        })
        .unwrap();
    assert_eq!(reads, ids);
    assert_eq!(acquisitions, [vec!["shared", "old"]]);
    assert_eq!((stat.files, stat.insertions, stat.deletions), (4, 2, 2));
    assert_eq!(changed.len(), stat.files);
    assert!(patch.contains("-old\n+new\n"));
    assert!(patch.contains("old mode 100644\nnew mode 100755"));
}

#[test]
fn patch_blob_acquisition_selects_singletons_and_preserves_payloads_and_errors() {
    let payload = b"\0binary\xff\n".to_vec();
    let actual = read_patch_blobs_with(
        &["one"],
        |id| {
            assert_eq!(id, "one");
            Ok(payload.clone())
        },
        |_| panic!("a singleton must not use the batch protocol"),
    )
    .unwrap();
    assert_eq!(actual, slice::from_ref(&payload));
    for ids in [&[][..], &["two", "one", "two"][..]] {
        let expected = vec![payload.clone(); ids.len()];
        assert_eq!(
            read_patch_blobs_with(
                ids,
                |_| panic!("only a singleton uses direct acquisition"),
                |requested| {
                    assert_eq!(requested, ids);
                    Ok(expected.clone())
                },
            )
            .unwrap(),
            expected
        );
    }
    for ids in [&["one"][..], &["one", "two"][..]] {
        let error = read_patch_blobs_with(
            ids,
            |_| Err(io::Error::from(io::ErrorKind::PermissionDenied).into()),
            |_| Err(io::Error::from(io::ErrorKind::InvalidData).into()),
        )
        .unwrap_err();
        assert_eq!(
            error.find_source::<io::Error>().unwrap().kind(),
            if ids.len() == 1 {
                io::ErrorKind::PermissionDenied
            } else {
                io::ErrorKind::InvalidData
            }
        );
    }
}

#[test]
fn untracked_advice_observes_nested_boundaries_resources_and_readme_priority() {
    let rules = PackagingRules::new(Some(&["/src/".into()]), None).unwrap();
    let resources = BTreeMap::from([
        ("missing".into(), "shared/missing".into()),
        ("tracked".into(), "shared/tracked".into()),
        ("present".into(), "shared/present".into()),
    ]);
    let side = PackageSide {
        dir: "pkg",
        rules: &rules,
        resources: &resources,
        auto_readme: true,
        case: PathCase::Sensitive,
    };
    let tracked_resources = BTreeMap::from([("tracked".into(), "shared/tracked".into())]);
    let listed = [
        "pkg/src/lib.rs",
        "pkg/src/nested/Cargo.toml",
        "pkg/src/nested/file",
        "pkg/src/tracked-nested/file",
        "pkg/README.md",
        "pkg/excluded",
    ]
    .map(str::to_owned);
    let tracked = ["pkg/src/tracked-nested/Cargo.toml", "pkg/README.txt"].map(str::to_owned);
    assert_eq!(
        untracked_released_with(&side, &tracked_resources, &tracked, &listed, |path| path
            != "shared/missing"),
        ["README.md", "present", "src/lib.rs"]
    );
}

#[test]
fn root_manifest_addressing_keeps_the_selected_workspace_prefix() {
    for (prefix, expected) in [("", "Cargo.toml"), ("nested", "nested/Cargo.toml")] {
        let git = GitRepo {
            root: PathBuf::from("unused"),
            prefix: prefix.into(),
        };
        assert_eq!(root_manifest_rel(&git), expected);
    }
}

#[test]
fn timeline_acquisition_preserves_meaningful_states_and_queries_only_the_endpoint_parent() {
    let commits = ["newest", "middle", "oldest"].map(str::to_owned);
    for presence in [
        Presence::Absent,
        Presence::Unpublished,
        Presence::Published(Version::new(1, 0, 0)),
    ] {
        for boundary in [false, true] {
            let mut observed = Vec::new();
            let mut parent_queries = Vec::new();
            let timeline = build_timeline_with(
                &commits,
                |commit| {
                    observed.push(commit.to_owned());
                    Ok(presence.clone())
                },
                |commit| {
                    parent_queries.push(commit.to_owned());
                    Ok(boundary)
                },
            )
            .unwrap();
            assert_eq!(observed, commits);
            assert_eq!(parent_queries, ["oldest"]);
            assert_eq!(timeline.len(), commits.len());
            for (entry, commit) in timeline.iter().zip(&commits) {
                assert_eq!(entry.commit, *commit);
                assert_eq!(entry.presence, presence);
                assert_eq!(entry.has_parent, commit != "oldest" || boundary);
            }
        }
    }
    build_timeline_with(
        &commits,
        |_| Err(io::Error::other("snapshot").into()),
        |_| panic!("no snapshot"),
    )
    .unwrap_err();
    build_timeline_with(
        &commits[..1],
        |_| Ok(Presence::Absent),
        |_| Err(io::Error::other("parent").into()),
    )
    .unwrap_err();
}

#[test]
fn captured_manifests_cache_recorded_paths_and_bound_implicit_members_to_the_workspace() {
    let root = parse_document(
        Path::new("nested/Cargo.toml"),
        "[workspace]\nmembers=['Member']\n[workspace.dependencies]\nshared={path='Helper'}\n",
    )
    .unwrap();
    let paths: BTreeMap<String, String> = [
        ("", "nested/Cargo.toml"),
        ("..", "Cargo.toml"),
        ("../outside", "outside/Cargo.toml"),
        ("Helper", "nested/Helper/Cargo.toml"),
        ("Member", "nested/Member/Cargo.toml"),
    ]
    .map(|(key, path)| (key.into(), path.into()))
    .into();
    let mut reads = Vec::new();
    let mut source = GitManifestSource {
        read: |path: &str| {
            reads.push(path.to_owned());
            parse_document(Path::new(path), if path == "nested/Member/Cargo.toml" {
                            "[package]\nname='member'\nversion='1.0.0'\n[dependencies]\nlocal={path='../helper'}\nroot={path='..'}\nparent={path='../..'}\noutside={path='../../outside'}\nbeyond={path='../../../absent'}\nshared.workspace=true\n"
                        } else {
                            assert_eq!(path, "nested/Cargo.toml");
                            "[workspace]\n"
                        }).map(Some)
        },
        workspace_prefix: "nested/",
        workspace: WorkspaceInherit::from_root(&root),
        paths: paths.clone(),
        parsed: BTreeMap::new(),
        case: PathCase::Insensitive,
    };
    assert_eq!(
        source.candidate_dirs(),
        paths.keys().cloned().collect::<Vec<_>>()
    );
    assert_eq!(
        source
            .path_edges("member")
            .unwrap()
            .into_iter()
            .collect::<BTreeSet<_>>(),
        ["", "Helper"].map(str::to_owned).into()
    );
    assert_eq!(source.manifest("MEMBER").unwrap().unwrap().name, "member");
    assert!(source.manifest("absent").unwrap().is_none());
    assert_eq!(source.path_edges("").unwrap(), Vec::<String>::new());
    assert_eq!(source.path_edges("absent").unwrap(), Vec::<String>::new());
    assert_eq!(reads, ["nested/Member/Cargo.toml", "nested/Cargo.toml"]);
}

#[test]
fn acquired_snapshots_distinguish_published_unpublished_and_absent_packages() {
    let git = GitRepo {
        root: PathBuf::from("unused"),
        prefix: "nested".into(),
    };
    let files = BTreeMap::from([
        (
            "nested/Cargo.toml",
            "[workspace]\nmembers=['public','private']\n",
        ),
        (
            "nested/public/Cargo.toml",
            "[package]\nname='public'\nversion='1.2.3'\n",
        ),
        (
            "nested/private/Cargo.toml",
            "[package]\nname='private'\nversion='1.0.0'\npublish=false\n",
        ),
        (
            "nested/unselected/Cargo.toml",
            "malformed unrelated content",
        ),
        ("nested/public/src/main.rs", "fn main() {}"),
    ]);
    let tree = HistoricalTree::new(
        files
            .keys()
            .map(|path| tree_entry(path, tree_mode(false)))
            .collect(),
    );
    let snapshot = load_snapshot_with(
        &git,
        PathCase::Sensitive,
        &BTreeMap::new(),
        Rc::new(tree),
        |path| {
            assert_ne!(path, "nested/unselected/Cargo.toml");
            Ok(files.get(path).map(|text| (*text).to_owned()))
        },
    )
    .unwrap();
    assert_eq!(
        snapshot_presence(&snapshot, "public"),
        Presence::Published(Version::new(1, 2, 3))
    );
    assert_eq!(
        snapshot_presence(&snapshot, "private"),
        Presence::Unpublished
    );
    assert_eq!(snapshot_presence(&snapshot, "missing"), Presence::Absent);
    assert_eq!(snapshot.packages.len(), 1);
    assert!(snapshot.packages.get("public").unwrap().has_lockfile_target);
    assert_eq!(snapshot.unpublished, BTreeSet::from(["private".into()]));
    let absent = load_snapshot_with(
        &git,
        PathCase::Sensitive,
        &BTreeMap::new(),
        Rc::default(),
        |_| panic!("no tracked manifest"),
    )
    .unwrap();
    assert!(absent.packages.is_empty());
    assert!(absent.unpublished.is_empty());
}
