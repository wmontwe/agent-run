//! `agent cleanup` and `agent uninstall`: what agent-run leaves behind once projects are gone,
//! or all of it. The cleanup crate decides what's gone; this lists it, asks, and has each
//! owner remove its part. Nothing is removed without a yes at the terminal.

use crate::services::Services;
use crate::{Paths, ask, images, session};
use ::cleanup::{Found, Inventory, describe, human};
use pod::Project;
use podman::{Object, Podman};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

fn list(podman: &Podman, args: &[&str]) -> Result<Vec<String>, String> {
    Ok(podman
        .run(args)
        .map_err(|e| e.to_string())?
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Volume and image sizes, where Podman reports them; none if it can't.
fn sizes(podman: &Podman) -> (BTreeMap<String, u64>, BTreeMap<String, u64>) {
    podman
        .run(&["system", "df", "--verbose", "--format", "json"])
        .map(|json| ::cleanup::sizes(&json))
        .unwrap_or_default()
}

/// The size of an image by ID: Podman lists IDs short or long, with or without `sha256:`.
fn image_size(sizes: &BTreeMap<String, u64>, id: &str) -> Option<u64> {
    let id = id.trim_start_matches("sha256:");
    sizes.iter().find_map(|(known, size)| {
        let known = known.trim_start_matches("sha256:");
        (known.starts_with(id) || id.starts_with(known)).then_some(*size)
    })
}

/// Images agent-run built that no tag names any more: what rebuilds left behind.
fn old_images(podman: &Podman) -> Result<Vec<String>, String> {
    let label = format!("label={}", images::INPUTS);
    list(
        podman,
        &[
            "images",
            "-q",
            "--filter",
            "dangling=true",
            "--filter",
            &label,
        ],
    )
}

/// What a project keeps in the state folder, each part removed by its owner.
fn forget_state(paths: &Paths, id: &str) -> Result<(), String> {
    approvals::Session::clear_project(&paths.state, id).map_err(|e| e.to_string())?;
    Services::forget_build(paths, id);
    pod::forget(&paths.state, id).map_err(|e| e.to_string())?;
    for dir in [paths.engram_requests(id), paths.engram_command(id)] {
        remove(&dir, fs::remove_dir_all(&dir))?;
    }
    let licenses = paths.licenses(id);
    remove(&licenses, fs::remove_file(&licenses))
}

fn remove(path: &Path, result: std::io::Result<()>) -> Result<(), String> {
    match result {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{}: {e}", path.display()))
        }
        _ => Ok(()),
    }
}

fn remove_volumes(podman: &Podman, volumes: &[String]) -> Result<(), String> {
    for volume in volumes {
        if podman
            .exists(Object::Volume, volume)
            .map_err(|e| e.to_string())?
        {
            podman
                .run(&["volume", "rm", volume])
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Removes images, reporting the ones still in use (a container of another namespace, such
/// as a test's) instead of forcing them.
fn remove_images(podman: &Podman, ids: &[String]) {
    for id in ids {
        if let Err(e) = podman.run(&["rmi", id]) {
            eprintln!("agent-run: kept image {id}: {e}");
        }
    }
}

/// Asks before removing; refuses without a terminal, since nothing is removed unconfirmed.
fn confirm(question: &str) -> Result<bool, String> {
    match ask(question)? {
        Some(yes) => Ok(yes),
        None => Err("nothing removed: run it in a terminal to confirm".into()),
    }
}

/// `agent cleanup [--unknown ID...]`: projects whose recorded checkout is gone, projects
/// without a record that the user names, and images rebuilds left behind.
pub fn cleanup(paths: &Paths, unknown: &[&str]) -> Result<(), String> {
    let podman = Podman::default();
    let ns = &paths.namespace;
    let _lock = pod::lock(&paths.state).map_err(|e| e.to_string())?;
    let label = format!("label={}", ns.label());
    let volumes: Vec<(String, String)> =
        list(&podman, &["volume", "ls", "-q", "--filter", &label])?
            .into_iter()
            .filter_map(|volume| pod::project_of_volume(ns, &volume).map(|id| (volume, id)))
            .collect();
    let records = pod::recorded(&paths.state);
    let running: BTreeSet<String> = pod::checkouts(&podman, ns)
        .map_err(|e| e.to_string())?
        .iter()
        .map(|checkout| Project::new(ns, checkout).id)
        .collect();
    let pending: BTreeSet<String> = records
        .iter()
        .map(|(id, _)| id)
        .chain(volumes.iter().map(|(_, id)| id))
        .filter(|id| engram::Engram::pending(&paths.engram_requests(id)))
        .cloned()
        .collect();
    let (volume_sizes, image_sizes) = sizes(&podman);
    let Found {
        gone,
        unknown: without_record,
        kept,
    } = ::cleanup::find(
        &Inventory {
            volumes: &volumes,
            records: &records,
            running: &running,
            pending: &pending,
            sizes: &volume_sizes,
        },
        |checkout| fs::symlink_metadata(checkout).is_ok(),
    );
    for id in unknown {
        if !without_record.iter().any(|p| p.id == *id) {
            return Err(format!(
                "{id} isn't a project without a record; `agent cleanup` lists them"
            ));
        }
    }
    let named: Vec<_> = without_record
        .iter()
        .filter(|p| unknown.contains(&p.id.as_str()))
        .cloned()
        .collect();
    let mut images = old_images(&podman)?;
    images.sort();
    images.dedup();

    for kept in &kept {
        eprintln!("agent-run: kept {}: {}", kept.id, kept.why);
    }
    let unnamed: Vec<_> = without_record
        .iter()
        .filter(|p| !unknown.contains(&p.id.as_str()))
        .collect();
    if !unnamed.is_empty() {
        eprintln!(
            "agent-run: projects without a recorded checkout (used before agent-run recorded them); \
             removed only when named, with `agent cleanup --unknown ID...`:"
        );
        for project in unnamed {
            eprintln!("  {}", describe(project));
        }
    }
    let projects: Vec<_> = gone.iter().chain(&named).collect();
    if projects.is_empty() && images.is_empty() {
        eprintln!("agent-run: nothing to clean up");
        return Ok(());
    }
    eprintln!("agent-run: would remove:");
    for project in &projects {
        eprintln!("  {}", describe(project));
    }
    if !images.is_empty() {
        let size: u64 = images
            .iter()
            .filter_map(|id| image_size(&image_sizes, id))
            .sum();
        eprintln!(
            "  {} old image{} from earlier builds, {}",
            images.len(),
            if images.len() == 1 { "" } else { "s" },
            human(size)
        );
    }
    if !confirm("Remove these?")? {
        eprintln!("agent-run: nothing removed");
        return Ok(());
    }
    for project in projects {
        remove_volumes(&podman, &project.volumes)?;
        forget_state(paths, &project.id)?;
    }
    remove_images(&podman, &images);
    eprintln!("agent-run: cleaned up");
    Ok(())
}

/// `agent cleanup --here`: the project containing `folder` starts over: its volumes (build
/// state, Gradle home, SDK) and state files. Its pod must not run.
pub fn reset(paths: &Paths, folder: &Path) -> Result<(), String> {
    let podman = Podman::default();
    let ns = &paths.namespace;
    let _lock = pod::lock(&paths.state).map_err(|e| e.to_string())?;
    // The deepest recorded checkout containing the folder: a project is named by its root.
    let Some((_, checkout)) = pod::recorded(&paths.state)
        .into_iter()
        .filter(|(_, checkout)| folder.starts_with(checkout))
        .max_by_key(|(_, checkout)| checkout.components().count())
    else {
        return Err(format!(
            "no agent-run project contains {}; nothing to reset",
            folder.display()
        ));
    };
    let project = Project::new(ns, &checkout);
    if podman
        .exists(Object::Pod, &project.pod())
        .map_err(|e| e.to_string())?
    {
        return Err(format!(
            "{}'s pod runs; end its sessions first (`agent restart` there ends them)",
            checkout.display()
        ));
    }
    if engram::Engram::pending(&paths.engram_requests(&project.id)) {
        return Err(format!(
            "{} has engram saves that aren't committed; start and end a session there to commit them first",
            checkout.display()
        ));
    }
    let mut volumes = Vec::new();
    for volume in project.volumes() {
        if podman
            .exists(Object::Volume, &volume)
            .map_err(|e| e.to_string())?
        {
            volumes.push(volume);
        }
    }
    let (sizes, _) = sizes(&podman);
    let size: u64 = volumes.iter().filter_map(|v| sizes.get(v)).sum();
    eprintln!(
        "agent-run: {} starts over: {} volume{} ({}), its pod's plan and approvals, its build credentials",
        checkout.display(),
        volumes.len(),
        if volumes.len() == 1 { "" } else { "s" },
        human(size)
    );
    if !confirm("Reset it?")? {
        eprintln!("agent-run: nothing removed");
        return Ok(());
    }
    remove_volumes(&podman, &volumes)?;
    forget_state(paths, &project.id)?;
    eprintln!("agent-run: reset; the next session builds its state anew");
    Ok(())
}

/// `agent uninstall [--all]`: everything agent-run runs and keeps in Podman (pods, volumes,
/// images) and its state folder; with `all` also the configuration and the agents' homes.
/// Refused while sessions run or engram saves wait to be committed.
pub fn uninstall(paths: &Paths, all: bool) -> Result<(), String> {
    let podman = Podman::default();
    let pending: Vec<String> = fs::read_dir(paths.state.join("engram"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| engram::Engram::pending(&entry.path()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    if !pending.is_empty() {
        return Err(format!(
            "engram saves aren't committed for {}; start and end a session in each project to commit them first",
            pending.join(", ")
        ));
    }
    let label = format!("label={}", paths.namespace.label());
    let volumes = list(&podman, &["volume", "ls", "-q", "--filter", &label])?;
    let image_label = format!("label={}", images::INPUTS);
    let mut images = list(&podman, &["images", "-q", "--filter", &image_label])?;
    // An image with several tags is listed once per tag.
    images.sort();
    images.dedup();
    let (volume_sizes, image_sizes) = sizes(&podman);
    let volume_size: u64 = volumes.iter().filter_map(|v| volume_sizes.get(v)).sum();
    let image_size_total: u64 = images
        .iter()
        .filter_map(|id| image_size(&image_sizes, id))
        .sum();
    // The cache is downloaded again when needed (`agent knowledge update --all`).
    let mut folders: Vec<&PathBuf> = vec![&paths.state, &paths.cache];
    if all {
        folders.extend([&paths.config, &paths.data]);
    }
    eprintln!("agent-run: would remove:");
    eprintln!(
        "  every pod and container, {} volume{} ({}: build state, Gradle homes, SDKs, the mirror's downloads)",
        volumes.len(),
        if volumes.len() == 1 { "" } else { "s" },
        human(volume_size)
    );
    eprintln!(
        "  {} image{} ({})",
        images.len(),
        if images.len() == 1 { "" } else { "s" },
        human(image_size_total)
    );
    for folder in &folders {
        eprintln!("  {}", folder.display());
    }
    if all {
        eprintln!("  (the policy, your instructions and knowledge list, and the agents' logins)");
    }
    if !confirm("Uninstall?")? {
        eprintln!("agent-run: nothing removed");
        return Ok(());
    }
    // Refuses while sessions run, before anything is removed.
    session::shutdown(paths, false)?;
    {
        let _lock = pod::lock(&paths.state).map_err(|e| e.to_string())?;
        for volume in list(&podman, &["volume", "ls", "-q", "--filter", &label])? {
            podman
                .run(&["volume", "rm", "--force", &volume])
                .map_err(|e| e.to_string())?;
        }
        remove_images(&podman, &images);
    }
    for folder in folders {
        remove(folder, fs::remove_dir_all(folder))?;
    }
    eprintln!("agent-run: uninstalled");
    if !all {
        eprintln!(
            "agent-run: kept your configuration in {} and the agents' homes in {}; `agent uninstall --all` removes them. `agent knowledge update --all` downloads the knowledge folder again",
            paths.config.display(),
            paths.data.display()
        );
    }
    eprintln!(
        "agent-run: the launcher itself is {}; remove it and the `agent` link on your PATH by hand",
        crate::repository().display()
    );
    Ok(())
}
