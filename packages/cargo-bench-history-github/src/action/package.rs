use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use ohno::AppError;
use toml::Value;

use crate::action::errors::{ActionIo, InvalidInput};

/// Resolves package ownership without relying on the process working directory.
///
/// Deleted paths use their nearest existing ancestor, while the workspace root itself
/// represents workspace scope. Real filesystem operations are covered by workflow tests.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn query_package(workspace: &Path, target: &Path) -> Result<Option<String>, AppError> {
    if !workspace.is_absolute() {
        return Err(InvalidInput::new("workspace", "requires an absolute path").into());
    }

    let workspace = fs::canonicalize(workspace)
        .map_err(|error| ActionIo::caused_by("resolve workspace", workspace, error))?;
    let target = workspace.join(target);
    let mut ancestor = target.as_path();
    let resolved = loop {
        match fs::canonicalize(ancestor) {
            Ok(path) => break path,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                ancestor = ancestor
                    .parent()
                    .ok_or_else(|| ActionIo::caused_by("resolve target", &target, error))?;
            }
            Err(error) => return Err(ActionIo::caused_by("resolve target", ancestor, error).into()),
        }
    };

    if !resolved.starts_with(&workspace) {
        return Err(InvalidInput::new("target", "is outside the workspace").into());
    }
    let mut directory = if resolved.is_file() {
        resolved
            .parent()
            .ok_or_else(|| InvalidInput::new("target", "requires a parent directory"))?
    } else {
        &resolved
    };

    while directory != workspace {
        let manifest = directory.join("Cargo.toml");
        match fs::read_to_string(&manifest) {
            Ok(contents) => {
                let parsed: Value = toml::from_str(&contents).map_err(|error| {
                    InvalidInput::caused_by("manifest", manifest.display().to_string(), error)
                })?;
                let name = parsed
                    .get("package")
                    .and_then(|package| package.get("name"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| InvalidInput::new("manifest", "package name is missing"))?;
                return Ok(Some(name.to_owned()));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(ActionIo::caused_by("read manifest", &manifest, error).into()),
        }
        directory = directory
            .parent()
            .ok_or_else(|| InvalidInput::new("target", "has no workspace ancestor"))?;
    }
    Ok(None)
}
