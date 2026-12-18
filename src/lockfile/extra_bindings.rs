//! Retain pins for requests outside the project toolset during an install merge.

use super::{Lockfile, LockfileTool, Platform, PlatformTarget, ToolRequest};
use crate::args::BackendArg;
use crate::config::Config;
use crate::task::{TaskToolValue, TaskToolValueExt};
use crate::tera::contains_template_syntax;
use crate::toolset::install_state::state_short;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

/// A request absent from the project toolset, identified by its selector and lock options.
pub(super) type ExtraBinding = (String, BTreeMap<String, String>);

/// `mise lock` also records task tools. A merge after installing a project
/// or task tool sees only the project toolset. Keep existing bindings for
/// tasks declared by this file's writers, without loading or rendering tasks.
pub(super) fn task_tool_bindings(
    config: &Config,
    configs: &[PathBuf],
    lockfile: &Lockfile,
) -> HashMap<String, HashSet<ExtraBinding>> {
    let mut bindings = HashMap::<String, HashSet<ExtraBinding>>::new();
    for (name, value) in config.inline_task_tools_for_lock(configs) {
        let Ok(ba) = name.parse::<BackendArg>() else {
            continue;
        };
        let short = state_short(&ba.short);
        let Some(entries) = lockfile.tools_for(&short) else {
            continue;
        };
        let specifier = match &value {
            TaskToolValue::String(version) => version,
            TaskToolValue::Map(map) => &map.version,
        };
        // Only rendered selectors are recorded. As for tracked-config pruning,
        // never run a task's template during install to discover its value.
        let dynamic = contains_template_syntax(specifier);
        for entry in entries {
            for selector in &entry.specifiers {
                if !dynamic && selector != specifier {
                    continue;
                }
                let mut candidate = value.clone();
                if dynamic {
                    match &mut candidate {
                        TaskToolValue::String(version) => *version = selector.clone(),
                        TaskToolValue::Map(map) => map.version = selector.clone(),
                    }
                }
                // Only compare options we can derive from literal data. Never
                // pass an unrendered option through a backend.
                if !candidate.has_template()
                    && let Ok(tool) = candidate.to_tool_arg(&name)
                    && let Some(request) = tool.tvr
                    && !matches_options(entry, &request)
                {
                    continue;
                }
                bindings
                    .entry(short.to_string())
                    .or_default()
                    .insert((selector.clone(), entry.options.clone()));
            }
        }
    }
    bindings
}

// A selector may have distinct platform-specific options, or a retired
// variant. Compare only against the platforms actually recorded for this row.
fn matches_options(entry: &LockfileTool, request: &ToolRequest) -> bool {
    let Ok(backend) = request.backend() else {
        return true;
    };
    let mut platforms = entry
        .platforms
        .keys()
        .chain(&entry.unsupported_platforms)
        .filter_map(|key| Platform::parse(key).ok())
        .peekable();
    let current = platforms.peek().is_none().then(Platform::current);
    platforms.chain(current).any(|platform| {
        backend
            .lockfile_options(request, &PlatformTarget::new(platform))
            .is_ok_and(|options| options == entry.options)
    })
}

/// Task tools and the Python a pipx tool selects can have their own pins.
/// Keep entries bound to their requests unless the merge locked the same
/// selector with the same options itself.
pub(super) fn preserve_extra_bindings(
    merged_tools: &mut Vec<LockfileTool>,
    existing_tools: Option<&Vec<LockfileTool>>,
    selected: &HashSet<ExtraBinding>,
) {
    let Some(existing_tools) = existing_tools else {
        return;
    };
    let binds = |tool: &LockfileTool, (specifier, options): &ExtraBinding| {
        tool.options == *options && tool.specifiers.contains(specifier)
    };
    let unlocked: Vec<&ExtraBinding> = selected
        .iter()
        .filter(|request| !merged_tools.iter().any(|tool| binds(tool, request)))
        .collect();
    for existing_tool in existing_tools {
        let bound: Vec<&ExtraBinding> = unlocked
            .iter()
            .copied()
            .filter(|request| binds(existing_tool, request))
            .collect();
        if bound.is_empty() {
            continue;
        }
        let mut tool = existing_tool.clone();
        tool.specifiers
            .retain(|specifier| bound.iter().any(|(selected, _)| selected == specifier));
        if let Some(shared) = merged_tools
            .iter_mut()
            .find(|other| other.version == tool.version && other.options == tool.options)
        {
            // A project and a task can select the same row by different names.
            shared.specifiers.extend(tool.specifiers);
        } else {
            merged_tools.push(tool);
        }
    }
}
