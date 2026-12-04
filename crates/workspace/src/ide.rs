//! IntelliJ's automatic Gradle reload: with it, an agent's edit to a build script runs on the
//! host through a sync. It's a per-project setting in `.idea/workspace.xml`
//! (`AutoImportSettings`' `autoReloadType`), SELECTIVE unless set.

use crate::{WorkspaceError, error};
use std::fs;
use std::path::Path;

const COMPONENT: &str = "<component name=\"AutoImportSettings\">";
const EMPTY_COMPONENT: &str = "<component name=\"AutoImportSettings\" />";
const OPTION: &str = "name=\"autoReloadType\" value=\"";
const OFF: &str = "NONE";

/// The setting's value, if the file states one.
fn setting(workspace: &str) -> Option<&str> {
    workspace
        .split(COMPONENT)
        .nth(1)
        .and_then(|component| component.split("</component>").next())
        .and_then(|component| component.split(OPTION).nth(1))
        .and_then(|rest| rest.split('"').next())
}

/// Refuses a checkout whose IntelliJ project reloads Gradle on external changes. Without
/// `.idea/` there's nothing to check. [`disable_ide_reload`] fixes it.
pub fn check_ide(checkout: &Path) -> Result<(), WorkspaceError> {
    if !checkout.join(".idea").is_dir() {
        return Ok(());
    }
    let workspace = fs::read_to_string(checkout.join(".idea/workspace.xml")).unwrap_or_default();
    match setting(&workspace) {
        Some(OFF) => Ok(()),
        other => Err(error(format!(
            "IntelliJ reloads the Gradle project on external changes ({}): agent edits to build scripts would run on the \
             host. Set Settings > Build Tools > \"Reload project after changes in the build scripts\" to off; for new \
             projects too, in File > New Projects Setup > Settings for New Projects.",
            other.unwrap_or("default")
        ))),
    }
}

/// `workspace.xml` with the reload off and everything else as it was: the option's value
/// changed, or the option or its component added. `None` if the text isn't a project file to
/// add to; an empty text gets a file of its own.
fn reload_off(workspace: &str) -> Option<String> {
    if workspace.trim().is_empty() {
        return Some(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<project version=\"4\">\n  {COMPONENT}\n    <option {OPTION}{OFF}\" />\n  </component>\n</project>\n"
        ));
    }
    if let Some(start) = workspace.find(COMPONENT) {
        let body = start + COMPONENT.len();
        let end = body + workspace[body..].find("</component>")?;
        return Some(match workspace[body..end].find(OPTION) {
            Some(at) => {
                let value = body + at + OPTION.len();
                let close = value + workspace[value..].find('"')?;
                format!("{}{OFF}{}", &workspace[..value], &workspace[close..])
            }
            None => format!(
                "{}\n    <option {OPTION}{OFF}\" />{}",
                &workspace[..body],
                &workspace[body..]
            ),
        });
    }
    let component = format!("{COMPONENT}\n    <option {OPTION}{OFF}\" />\n  </component>");
    if workspace.contains(EMPTY_COMPONENT) {
        return Some(workspace.replacen(EMPTY_COMPONENT, &component, 1));
    }
    let end = workspace.rfind("</project>")?;
    Some(format!(
        "{}  {component}\n{}",
        &workspace[..end],
        &workspace[end..]
    ))
}

/// Turns the reload off in the checkout's `.idea/workspace.xml`, in place, changing nothing
/// else, then checks it as [`check_ide`] does. Only on the user's yes: it's their project file.
pub fn disable_ide_reload(checkout: &Path) -> Result<(), WorkspaceError> {
    let path = checkout.join(".idea/workspace.xml");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(error(format!("{}: {e}", path.display()))),
    };
    let changed = reload_off(&text).ok_or_else(|| {
        error(format!(
            "{}: not a project file agent-run can change; turn the reload off in IntelliJ",
            path.display()
        ))
    })?;
    fs::write(&path, changed).map_err(|e| error(format!("{}: {e}", path.display())))?;
    check_ide(checkout)
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<project version=\"4\">\n  <component name=\"AutoImportSettings\">\n    <option name=\"autoReloadType\" value=\"SELECTIVE\" />\n  </component>\n  <component name=\"Other\" />\n</project>\n";

    #[test]
    fn changes_only_the_value() {
        let changed = reload_off(XML).unwrap();
        assert_eq!(changed, XML.replace("SELECTIVE", "NONE"));
        assert_eq!(setting(&changed), Some("NONE"));
        assert_eq!(reload_off(&changed).unwrap(), changed);
    }

    #[test]
    fn adds_the_option_or_the_component() {
        let without_option = XML.replace(
            "    <option name=\"autoReloadType\" value=\"SELECTIVE\" />\n",
            "    <option name=\"x\" value=\"1\" />\n",
        );
        let changed = reload_off(&without_option).unwrap();
        assert_eq!(setting(&changed), Some("NONE"));
        assert!(changed.contains("<option name=\"x\" value=\"1\" />"));

        let empty =
            "<project version=\"4\">\n  <component name=\"AutoImportSettings\" />\n</project>\n";
        let changed = reload_off(empty).unwrap();
        assert_eq!(setting(&changed), Some("NONE"));
        assert_eq!(changed.matches("AutoImportSettings").count(), 1);

        let none = "<project version=\"4\">\n  <component name=\"Other\" />\n</project>\n";
        let changed = reload_off(none).unwrap();
        assert_eq!(setting(&changed), Some("NONE"));
        assert!(changed.starts_with("<project version=\"4\">\n  <component name=\"Other\" />\n"));
        assert!(changed.ends_with("</component>\n</project>\n"));
    }

    #[test]
    fn creates_a_missing_file_and_refuses_one_it_cant_read() {
        assert_eq!(setting(&reload_off("").unwrap()), Some("NONE"));
        assert_eq!(reload_off("not xml"), None);
        assert_eq!(reload_off(&format!("{COMPONENT} no end")), None);
    }
}
