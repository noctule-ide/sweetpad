//! The PIF of a workspace as Xcode's last build wrote it to
//! `$(OBJROOT)/XCBuildData/PIFCache`: the workspace, its projects and their
//! targets in one JSON file each, named after a hash of the content.
//!
//! It holds what the Swift packages a target links impart to it, e.g. the
//! header path and module map of a C target. [`crate::pif`] reads these from
//! a dump of the local packages; the remote ones are only here.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use serde_json::Value as Json;

use crate::pif::{assignments, package_configuration};
use crate::project::standardize;
use crate::xcconfig::Assignment;

/// The targets of one workspace file of the cache.
struct Workspace {
    /// The workspace file and its modification time, which stamp the rest.
    file: PathBuf,
    modified: SystemTime,
    /// Each target by its guid, with the path of its project.
    targets: HashMap<String, (Json, PathBuf)>,
}

static CACHE: Mutex<Option<Arc<Workspace>>> = Mutex::new(None);

/// What the packages `target` of `project` links impart to it, directly or
/// through other package targets, for the app configuration `configuration`.
/// Empty before a build of `container` wrote the cache. Paths into
/// `SourcePackages/checkouts` are mapped to the checkouts of `objroot`'s
/// DerivedData: the cache keeps a target's file while its content hash
/// doesn't change, which can name the checkouts of another DerivedData.
#[must_use]
pub fn imparted_settings(
    objroot: &Path,
    container: &Path,
    project: &Path,
    target: &str,
    configuration: &str,
) -> Vec<Assignment> {
    let Some(workspace) = workspace(&objroot.join("XCBuildData/PIFCache"), container) else {
        return Vec::new();
    };
    let project = standardize(project);
    let Some((app, _)) = workspace
        .targets
        .values()
        .find(|(t, path)| t["name"] == target && *path == project)
    else {
        return Vec::new();
    };
    let checkouts = objroot
        .parent()
        .and_then(Path::parent)
        .map(|dd| dd.join("SourcePackages/checkouts"));
    let wanted = package_configuration(configuration);
    let mut out = Vec::new();
    let mut queue: Vec<&str> = package_dependencies(app).rev().collect();
    let mut seen = HashSet::new();
    while let Some(guid) = queue.pop() {
        if !seen.insert(guid) {
            continue;
        }
        let Some((dependency, _)) = workspace.targets.get(guid) else {
            continue;
        };
        let settings = dependency["buildConfigurations"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|c| c["name"] == wanted)
            .and_then(|c| c["impartedBuildProperties"]["buildSettings"].as_object());
        for (key, value) in settings.into_iter().flatten() {
            out.extend(assignments(key, &rebase(value, checkouts.as_deref())));
        }
        queue.extend(package_dependencies(dependency).rev());
    }
    out
}

/// The guids of the package products and targets `target` depends on.
fn package_dependencies(target: &Json) -> impl DoubleEndedIterator<Item = &str> {
    target["dependencies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["guid"].as_str())
        .filter(|guid| guid.starts_with("PACKAGE-"))
}

/// `value` with each path into a `SourcePackages/checkouts` in `checkouts`.
fn rebase(value: &Json, checkouts: Option<&Path>) -> Json {
    const MARKER: &str = "/SourcePackages/checkouts/";
    let one = |s: &str| match (s.find(MARKER), checkouts) {
        (Some(at), Some(dir)) if s.starts_with('/') => Json::String(
            dir.join(&s[at + MARKER.len()..])
                .to_string_lossy()
                .into_owned(),
        ),
        _ => Json::String(s.to_string()),
    };
    match value {
        Json::String(s) => one(s),
        Json::Array(items) => Json::Array(
            items
                .iter()
                .map(|item| item.as_str().map_or_else(|| item.clone(), one))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The newest workspace file of `cache` for `container`, with its targets.
fn workspace(cache: &Path, container: &Path) -> Option<Arc<Workspace>> {
    let container = standardize(container);
    let (file, modified, content) = fs::read_dir(cache.join("workspace"))
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let modified = entry.metadata().ok()?.modified().ok()?;
            let content: Json = serde_json::from_slice(&fs::read(entry.path()).ok()?).ok()?;
            let path = standardize(Path::new(content["path"].as_str()?));
            (path == container).then(|| (entry.path(), modified, content))
        })
        .max_by_key(|(_, modified, _)| *modified)?;
    let mut cached = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(hit) = cached
        .as_ref()
        .filter(|w| w.file == file && w.modified == modified)
    {
        return Some(Arc::clone(hit));
    }
    let read = |kind: &str, signature: &str| -> Option<Json> {
        let bytes = fs::read(cache.join(kind).join(format!("{signature}-json"))).ok()?;
        serde_json::from_slice(&bytes).ok()
    };
    let mut targets = HashMap::new();
    for signature in content["projects"].as_array().into_iter().flatten() {
        let Some(project) = signature.as_str().and_then(|s| read("project", s)) else {
            continue;
        };
        let path = standardize(Path::new(project["path"].as_str().unwrap_or_default()));
        for signature in project["targets"].as_array().into_iter().flatten() {
            if let Some(target) = signature.as_str().and_then(|s| read("target", s))
                && let Some(guid) = target["guid"].as_str()
            {
                targets.insert(guid.to_string(), (target.clone(), path.clone()));
            }
        }
    }
    let workspace = Arc::new(Workspace {
        file,
        modified,
        targets,
    });
    *cached = Some(Arc::clone(&workspace));
    Some(workspace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use serde_json::json;

    fn write(dir: &Path, kind: &str, signature: &str, content: &Json) {
        let dir = dir.join(kind);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{signature}-json")), content.to_string()).unwrap();
    }

    fn imparting(guid: &str, name: &str, header_path: &str, dependencies: &[&str]) -> Json {
        json!({
            "guid": guid,
            "name": name,
            "dependencies": dependencies.iter().map(|g| json!({"guid": g})).collect::<Vec<_>>(),
            "buildConfigurations": [
                {"name": "Debug", "impartedBuildProperties": {"buildSettings": {
                    "HEADER_SEARCH_PATHS": [header_path, "$(inherited)"],
                    "OTHER_SWIFT_FLAGS": ["-Xcc", format!("-fmodule-map-file=$(GENERATED_MODULEMAP_DIR)/{name}.modulemap"), "$(inherited)"],
                }}},
                {"name": "Release", "impartedBuildProperties": {"buildSettings": {}}},
            ],
        })
    }

    /// The checkouts the cache names, of another DerivedData.
    const OTHER: &str =
        "/Users/me/Library/Developer/Xcode/DerivedData/App-other/SourcePackages/checkouts";

    /// `App` links the product `Kit`, which builds the C target `Kit` on top
    /// of `Base`; `Watch` is an app target it embeds, whose packages it
    /// doesn't link. An older workspace file names another project.
    fn write_cache(cache: &Path) {
        let other = OTHER;
        write(
            cache,
            "workspace",
            "WORKSPACE@old",
            &json!({"path": "/src/App.xcworkspace", "projects": ["PROJECT@stale"]}),
        );
        write(
            cache,
            "workspace",
            "WORKSPACE@new",
            &json!({"path": "/src/App.xcworkspace", "projects": ["PROJECT@app", "PACKAGE@kit"]}),
        );
        write(
            cache,
            "project",
            "PROJECT@app",
            &json!({"path": "/src/App.xcodeproj", "targets": ["TARGET@app", "TARGET@watch"]}),
        );
        write(
            cache,
            "project",
            "PACKAGE@kit",
            &json!({"path": format!("{other}/Kit/Package.swift"), "targets": ["TARGET@product", "TARGET@kit", "TARGET@base", "TARGET@other"]}),
        );
        write(
            cache,
            "target",
            "TARGET@app",
            &json!({"guid": "APP", "name": "App", "dependencies": [{"guid": "WATCH"}, {"guid": "PACKAGE-PRODUCT:Kit"}]}),
        );
        write(
            cache,
            "target",
            "TARGET@watch",
            &json!({"guid": "WATCH", "name": "Watch", "dependencies": [{"guid": "PACKAGE-PRODUCT:Other"}]}),
        );
        write(
            cache,
            "target",
            "TARGET@product",
            &json!({"guid": "PACKAGE-PRODUCT:Kit", "name": "Kit", "dependencies": [{"guid": "PACKAGE-TARGET:Kit"}]}),
        );
        write(
            cache,
            "target",
            "TARGET@kit",
            &imparting(
                "PACKAGE-TARGET:Kit",
                "Kit",
                &format!("{other}/Kit/include"),
                &["PACKAGE-TARGET:Base"],
            ),
        );
        write(
            cache,
            "target",
            "TARGET@base",
            &imparting(
                "PACKAGE-TARGET:Base",
                "Base",
                &format!("{other}/Kit/Base"),
                &[],
            ),
        );
        write(
            cache,
            "target",
            "TARGET@other",
            &imparting("PACKAGE-PRODUCT:Other", "Other", "/other", &[]),
        );
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        fs::File::options()
            .write(true)
            .open(cache.join("workspace/WORKSPACE@old-json"))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    /// The packages a target links impart their settings, with the checkouts
    /// of the DerivedData in use.
    #[test]
    fn a_target_gets_what_the_packages_it_links_impart() {
        let dd = TempDir::new("sweetpad-pif-cache");
        let objroot = dd.join("Build/Intermediates.noindex");
        let cache = objroot.join("XCBuildData/PIFCache");
        write_cache(&cache);

        let imparted = imparted_settings(
            &objroot,
            Path::new("/src/App.xcworkspace"),
            Path::new("/src/App.xcodeproj"),
            "App",
            "Debug",
        );
        let headers: Vec<&str> = imparted
            .iter()
            .filter(|a| a.key == "HEADER_SEARCH_PATHS")
            .map(|a| a.value.as_str())
            .collect();
        let checkouts = dd.join("SourcePackages/checkouts");
        let checkouts = checkouts.to_string_lossy();
        assert_eq!(
            headers,
            [
                format!("{checkouts}/Kit/include $(inherited)"),
                format!("{checkouts}/Kit/Base $(inherited)"),
            ]
        );
        assert!(imparted.iter().any(|a| a.key == "OTHER_SWIFT_FLAGS"
            && a.value.contains("$(GENERATED_MODULEMAP_DIR)/Kit.modulemap")));

        assert!(
            imparted_settings(
                &objroot,
                Path::new("/src/App.xcworkspace"),
                Path::new("/src/App.xcodeproj"),
                "App",
                "Release"
            )
            .is_empty()
        );
        assert!(
            imparted_settings(
                &objroot,
                Path::new("/src/Other.xcworkspace"),
                Path::new("/src/App.xcodeproj"),
                "App",
                "Debug"
            )
            .is_empty()
        );
    }
}
