//! External acquisition for classify.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crp_versioning::classify::*;
use crp_workspace::manifest::{
    PathCase, WorkspaceInherit, parse_document, parse_workspace_members,
};

use crate::git_fixture::Repository;

#[test]
#[cfg_attr(miri, ignore = "reads historical manifests from a real Git repository")]
fn historical_paths_distinguish_local_inherited_and_outside_members() {
    let fixture = Repository::new();
    let root = "[workspace]\n\
        members = ['packages/member']\n\
        [workspace.dependencies]\n\
        inherited = { path = 'inherited' }\n\
        root = { path = '.' }\n\
        parent = { path = '..' }\n\
        outside = { path = '../outside' }\n";
    fixture.write("nested/Cargo.toml", root.as_bytes());
    fixture.write(
        "nested/packages/member/Cargo.toml",
        b"[package]\nname = 'member'\nversion = '1.2.3'\n\
          [dependencies]\nlocal = { path = '../local' }\n\
          root_local = { path = '../..' }\n\
          parent_local = { path = '../../..' }\n\
          outside_local = { path = '../../../outside' }\n\
          beyond_repository = { path = '../../../../missing' }\n\
          inherited.workspace = true\nroot.workspace = true\n\
          parent.workspace = true\noutside.workspace = true\n",
    );
    for path in ["nested/packages/local", "nested/inherited", "outside"] {
        fixture.write(
            &format!("{path}/Cargo.toml"),
            b"[package]\nname = 'helper'\nversion = '1.2.3'\n",
        );
    }
    fixture.command(&["add", "nested", "outside"]);
    fixture.command(&["commit", "--quiet", "-m", "dependency paths"]);
    let commit = fixture.command(&["rev-parse", "HEAD"]);
    let git = fixture.repo();
    let root = parse_document(Path::new("nested/Cargo.toml"), root).unwrap();
    let paths = [
        ("", "nested/Cargo.toml"),
        ("packages/member", "nested/packages/member/Cargo.toml"),
        ("packages/local", "nested/packages/local/Cargo.toml"),
        ("inherited", "nested/inherited/Cargo.toml"),
        ("../outside", "outside/Cargo.toml"),
    ]
    .map(|(directory, path)| (directory.to_string(), path.to_string()))
    .into();
    let mut source = GitManifestSource {
        read: |path: &str| {
            git.show_file(commit.trim(), path)?
                .map(|text| parse_document(Path::new(path), &text))
                .transpose()
        },
        workspace_prefix: "nested/",
        case: PathCase::Sensitive,
        workspace: WorkspaceInherit::from_root(&root),
        paths,
        parsed: BTreeMap::new(),
    };

    assert_eq!(
        source.candidate_dirs(),
        [
            "",
            "../outside",
            "inherited",
            "packages/local",
            "packages/member"
        ]
    );
    let edges = source.path_edges("packages/member").unwrap();
    assert_eq!(
        edges.into_iter().collect::<BTreeSet<_>>(),
        ["", "inherited", "packages/local"]
            .map(str::to_string)
            .into()
    );
    assert_eq!(source.path_edges("").unwrap(), Vec::<String>::new());
    assert_eq!(source.path_edges("absent").unwrap(), Vec::<String>::new());

    let members = parse_workspace_members(
        &root.to_string(),
        Path::new("nested/Cargo.toml"),
        PathCase::Sensitive,
    )
    .unwrap();
    assert_eq!(
        resolve_members(&mut source, &members).unwrap(),
        ["", "inherited", "packages/local", "packages/member"]
            .map(str::to_string)
            .into()
    );
}
