use eyre::Result;

/// [experimental] Run a trusted local flake app
///
/// Uses the signed Nix cache by default. On Linux, --build-local can
/// build a missing app in Bubblewrap. Review the builder and program
/// first. The app itself runs with your permissions in the current
/// directory. No shell hooks run. Repeat the approvals for offline use.
///
/// On Linux, --sandbox uses Bubblewrap to present the original /nix/store
/// paths inside a private filesystem. The app has no checkout, host
/// environment or network access. It inherits standard input and output.
/// This mode requires a signed app and cannot be combined with --build-local.
/// A sandbox error stops the command without retrying it on the host.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise flake run -- --version", help = "Run the default app"),
    example("mise flake run .#demo -- --version", help = "Run a named app")
)]
pub(super) struct Run {
    #[usage(flatten)]
    source: super::Source,

    #[usage(flatten)]
    approvals: super::build::Approvals,

    /// Run in a temporary directory with the original store paths (Linux only)
    #[usage(long)]
    sandbox: bool,

    /// Arguments passed directly to the selected executable
    #[usage(double_dash = "required", value_name = "ARGS")]
    args: Vec<String>,
}

impl Run {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn run(self) -> Result<()> {
        let config = crate::config::Config::get().await?;
        let status = crate::backend::nix_flake::run(
            config,
            self.source.into(),
            self.args,
            self.sandbox,
            self.approvals.into(),
        )
        .await?;
        super::exit_status(status)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) async fn run(self) -> Result<()> {
        eyre::bail!("running Nix flake apps requires Linux or macOS")
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn local_app_permissions_end_at_double_dash() {
    use crate::cli::{Cli, Commands};
    let argv = [
        "mise",
        "flake",
        "run",
        ".#demo",
        "--build-local",
        "--build-dependency",
        "helper.drv",
        "--",
        "--build-dependency",
        "app-arg",
        "--sandbox",
    ]
    .map(std::ffi::OsStr::new);
    let Some(Commands::Flake(flake)) = Cli::parse_from_argv(&argv).unwrap().command else {
        panic!()
    };
    let super::Command::Run(run) = flake.command else {
        panic!()
    };
    let options: crate::backend::nix_flake::BuildOptions = run.approvals.into();
    assert!(options.build_local && !run.sandbox);
    assert_eq!(options.build_dependency, ["helper.drv"]);
    assert_eq!(run.args, ["--build-dependency", "app-arg", "--sandbox"]);
}
