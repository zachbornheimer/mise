use super::build;
use super::output::{self, Prefix};
use super::runtime;
use super::{Config, Settings, SettingsExt, Target};
#[cfg(any(not(target_os = "macos"), test))]
use crate::cmd::RunningPidGuard;
use eyre::{Result, WrapErr};
use mise_pkg::nix::Client;
use mise_pkg_nix_build::{AppProgram, ResolvedInstallable};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::Arc;
use std::time::Duration;

#[cfg(target_os = "linux")]
mod sandbox;
#[cfg(target_os = "linux")]
mod workers;

/// Run an explicitly selected app. Resolve and discovery never call this function.
pub async fn run(
    config: Arc<Config>,
    request: super::Request,
    args: Vec<String>,
    sandbox: bool,
    options: build::BuildOptions,
) -> Result<ExitStatus> {
    eyre::ensure!(
        !sandbox || cfg!(target_os = "linux"),
        "sandboxed Nix apps require Linux"
    );
    eyre::ensure!(
        !options.build_local || (!sandbox && cfg!(target_os = "linux")),
        "--build-local for apps requires Linux and cannot be combined with --sandbox"
    );
    build::with_selection(
        config,
        request,
        Target::App,
        options,
        move |resolved, root, local| {
            #[cfg(target_os = "linux")]
            if sandbox {
                let (program, lease) = sandbox_program(
                    resolved,
                    root,
                    &Client::default(),
                    Settings::get().offline(),
                    runtime::transport(),
                )?;
                return sandbox::run(&lease, || Ok(program.spawn_trusted(&args)?))
                    .wrap_err("running sandboxed flake app");
            }
            let mut app = stage(
                resolved,
                root,
                &Client::default(),
                Settings::get().offline(),
                local,
                runtime::transport(),
            )?;
            run_app(app.command(args), &mut app.dir).wrap_err("running verified flake app")
        },
    )
    .await
}

// Keep the app visible to mise's Ctrl-C handler even if only the parent
// receives the signal. Dropping the async caller cannot cancel this wait.
fn run_app(command: Command, dir: &mut Prefix) -> Result<ExitStatus> {
    let result = run_foreground(command, dir);
    // The blocking result can win the race with the async Ctrl-C handler.
    if mise_util::cancel::is_cancelled() {
        return Err(crate::request_exit(130));
    }
    result
}

fn run_foreground(mut command: Command, dir: &mut Prefix) -> Result<ExitStatus> {
    // Inherit the foreground process group and controlling terminal. Even
    // with redirected stdin, an app can still prompt through /dev/tty.
    #[cfg(target_os = "linux")]
    let workers = workers::Workers::track(&mut command)?;
    #[cfg(target_os = "macos")]
    let watch = crate::cmd::ForegroundWatch::arm();
    let running = dir.lease.before_launch()?;
    if mise_util::cancel::is_cancelled() {
        running.finish()?;
        return Err(crate::request_exit(130));
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            running.finish()?;
            return Err(err.into());
        }
    };
    drop(command);
    // Preserve both the prefix and marker if the child might still be live.
    dir.retained = true;
    // Leave time for reaping and prefix cleanup inside main's one-second
    // runtime shutdown window, including when the async caller was dropped.
    #[cfg(target_os = "macos")]
    let status = watch.wait(&mut child, Duration::from_millis(500))?;
    #[cfg(not(target_os = "macos"))]
    let status = RunningPidGuard::wait_foreground(&mut child, Duration::from_millis(500))?;
    #[cfg(target_os = "linux")]
    if let Err(err) = workers.finish() {
        warn!(
            "Could not confirm flake worker exit ({err}), keeping {} and its running marker",
            dir.path.display()
        );
        return Ok(status);
    }
    dir.retained = false;
    running.finish()?;
    Ok(status)
}

struct Staged {
    dir: Prefix,
    program: PathBuf,
}

impl Staged {
    fn command(&self, args: Vec<String>) -> Command {
        let mut command = Command::new(&self.program);
        command.args(args);
        command
    }
}

fn stage<R: Read>(
    resolved: &ResolvedInstallable,
    root: &Path,
    client: &Client,
    offline: bool,
    local: Option<build::Local<'_>>,
    fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<Staged> {
    let app = AppProgram::new(resolved)?;
    let (dir, program) = build::stage(
        resolved,
        output::Purpose::Run(&app),
        root,
        client,
        offline,
        local,
        fetch,
    )?;
    Ok(Staged { dir, program })
}

// Share only the signed output with host runs. Recheck the selected program
// against the verbatim closure and never retry a sandbox failure on host.
#[cfg(target_os = "linux")]
fn sandbox_program<R: Read>(
    resolved: &ResolvedInstallable,
    root: &Path,
    client: &Client,
    offline: bool,
    mut fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<(mise_pkg_nix_build::CachedProgram, Arc<runtime::Lease>)> {
    use mise_pkg_nix_build::{CachedProgramReceipt, SubstitutionReceipt};
    let app = AppProgram::new(resolved)?;
    let path = app.store_path();
    let cache = output::signed_output(root, path)?;
    if let Some(saved) = cache.read::<output::SignedOutput>()? {
        return Ok((
            app.replay(
                &CachedProgramReceipt::from(saved.receipt),
                &cache.store,
                &[client],
            )?,
            cache.lease,
        ));
    }
    eyre::ensure!(
        !offline,
        "missing signed sandboxed app receipt for {path} in offline mode"
    );
    let (program, receipt) = app
        .stage_recorded(&cache.store, &[client], |_, key| {
            fetch(key).map_err(|err| output::cache_error(key, err))
        })?
        .ok_or_else(|| eyre::eyre!("{path} is missing from the signed Nix cache"))?;
    cache.publish(&output::SignedOutput::from(SubstitutionReceipt::try_from(
        receipt,
    )?))?;
    Ok((program, cache.lease))
}

#[cfg(test)]
mod tests;
