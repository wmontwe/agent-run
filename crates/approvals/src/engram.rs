//! A project's declared engram package, `projects."<checkout>".engram`. Only the user declares
//! it: the package decides what containers mount and which save script runs on the host, so
//! it's never read from the checkout.

use crate::{ApprovalError, Style, child, error, parse, project_key};
use std::path::Path;
use toml_edit::{Item, value};

/// How a path is written in the policy: with `~/` when it's in `home`.
fn written(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Declares `package` as the checkout's engram package, replacing an earlier one; `None` if
/// it's already declared. The value is written as given (`~/` within `home`), and compared
/// as written, since the package needn't exist where the policy is edited.
pub fn policy_set_engram(
    text: &str,
    checkout: &Path,
    home: &Path,
    package: &Path,
) -> Result<Option<String>, ApprovalError> {
    let mut doc = parse(text)?;
    let root = doc.as_table_mut() as &mut dyn toml_edit::TableLike;
    let projects = child(root, "projects", true, Style::Implicit, "projects")?.expect("created");
    let key = project_key(projects, checkout, home)?;
    let name = format!("projects.\"{key}\"");
    let project = child(projects, &key, true, Style::Header, &name)?.expect("created");
    let new = written(package, home);
    match project.get("engram") {
        Some(item) if item.as_str() == Some(new.as_str()) => return Ok(None),
        Some(item) if item.as_str().is_none() => {
            return Err(error(format!(
                "{name}.engram isn't a path; edit the policy by hand"
            )));
        }
        _ => {}
    }
    // Keeps a comment on the line it replaces.
    match project.get_mut("engram").and_then(Item::as_value_mut) {
        Some(old) => {
            let decor = old.decor().clone();
            *old = new.into();
            *old.decor_mut() = decor;
        }
        None => {
            project.insert("engram", value(new));
        }
    }
    Ok(Some(doc.to_string()))
}

/// Removes the checkout's engram declaration; `None` if it has none.
pub fn policy_remove_engram(
    text: &str,
    checkout: &Path,
    home: &Path,
) -> Result<Option<String>, ApprovalError> {
    let mut doc = parse(text)?;
    let root = doc.as_table_mut() as &mut dyn toml_edit::TableLike;
    let Some(projects) = child(root, "projects", false, Style::Implicit, "projects")? else {
        return Ok(None);
    };
    let key = project_key(projects, checkout, home)?;
    let name = format!("projects.\"{key}\"");
    let Some(project) = child(projects, &key, false, Style::Header, &name)? else {
        return Ok(None);
    };
    if project.remove("engram").is_none() {
        return Ok(None);
    }
    Ok(Some(doc.to_string()))
}
