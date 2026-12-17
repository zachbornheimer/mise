//! Select package groups for the command and each task's owning project.
use super::Scope;
use crate::config::{Config, Settings};
use crate::task::task_list::GlobalTasks;
use crate::task::{Task, TaskLoadContext};
use eyre::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

fn enabled() -> bool {
    Settings::get().experimental_enabled(&mise_config::experimental::PACKAGES)
}

/// A global lock uses only global declarations, even inside a project with
/// its own packages and tasks of the same name.
pub async fn lock_scopes(config: &Config, global: bool, local: bool) -> Result<Vec<Scope>> {
    let project = Scope::project_for(config, global)?;
    let globals = if global {
        GlobalTasks::Only
    } else {
        GlobalTasks::Exclude
    };
    let all = !global && config.monorepo_lockfile_root().is_some();
    let mut groups = collect_scopes(
        config,
        project,
        TaskLoadContext {
            globals,
            load_all: all,
            ..Default::default()
        },
        Discovery::Required,
    )
    .await?;
    groups.retain(|scope| scope.global == global && scope.local == local);
    Ok(groups)
}

pub async fn scopes(config: &Config, project: Option<Scope>) -> Result<Vec<Scope>> {
    collect_scopes(
        config,
        project,
        TaskLoadContext::default(),
        Discovery::Required,
    )
    .await
}

pub async fn install_scopes(config: &Config, monorepo: bool) -> Result<Vec<Scope>> {
    collect_scopes(
        config,
        Scope::project(config)?,
        TaskLoadContext {
            load_all: monorepo,
            ..Default::default()
        },
        Discovery::Install,
    )
    .await
}

enum Discovery {
    Required,
    Install,
}

/// With packages enabled, discover script headers and included task files too.
/// Otherwise only load explicit declarations so the feature gate can report them.
async fn collect_scopes(
    config: &Config,
    project: Option<Scope>,
    context: TaskLoadContext,
    discovery: Discovery,
) -> Result<Vec<Scope>> {
    let mut result = Vec::new();
    let mut projects = BTreeMap::new();
    if context.load_all && enabled() {
        for view in config.monorepo_config_hierarchies().await? {
            let roots = Scope::project(&view)?;
            result.extend(roots.clone());
            if let Some(root) = &view.project_root {
                projects.insert(root.clone(), (view, roots));
            }
        }
    }
    let declared = config.config_files.values().any(|file| {
        file.tasks().iter().any(|t| !t.packages.is_empty())
            || file
                .task_templates()
                .values()
                .any(|t| !t.packages.is_empty())
    });
    if enabled() || declared {
        let tasks = match config.tasks_with_context(Some(&context)).await {
            Ok(tasks) => Some(tasks),
            // An unreachable task include must not break a plain install.
            // Leave existing task locks alone, as for tool lock updates.
            Err(err) if matches!(discovery, Discovery::Install) && !declared => {
                warn!("skipping task package discovery: failed to load tasks: {err:#}");
                None
            }
            Err(err) => return Err(err),
        };
        for task in tasks
            .iter()
            .flat_map(|tasks| tasks.values())
            .filter(|t| !t.packages.is_empty())
        {
            let (view, owner) = task
                .config_root
                .as_ref()
                .and_then(|dir| projects.get(dir))
                .map_or((config, &project), |(view, roots)| (view.as_ref(), roots));
            result.push(Scope::from_task(view, owner.as_ref(), task)?);
        }
    }
    result.extend(project);
    // Several children can inherit the same project group.
    let mut seen = BTreeSet::new();
    result.retain(|scope| seen.insert((scope.path.clone(), scope.id.clone())));
    Ok(result)
}

/// A task invoked from another monorepo directory inherits packages from its
/// own config hierarchy, regardless of where the caller happens to be.
pub async fn task_config(config: &Config, task: &Task) -> Result<Option<Arc<Config>>> {
    let Some(dir) = task.config_root.as_deref() else {
        return Ok(None);
    };
    if !enabled()
        || config.monorepo_root().is_none()
        || Some(dir) == config.project_root.as_deref()
        || task.global
    {
        return Ok(None);
    }
    let (paths, idiomatic) = crate::config::load_config_hierarchy_from_dir(dir).await?;
    let files = crate::config::load_config_files_from_paths(&paths, &idiomatic).await?;
    Ok(Some(config.with_config_files(files)))
}
