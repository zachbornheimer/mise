use eyre::Result;

use crate::system::history::{local, owner, store};

/// Inspect or clear the record of the operation that holds the history lock
///
/// `operation.json` in the history directory names the mise command that
/// holds the history operation lock, with its pid and start time. mise clears
/// a record whose owner is gone on the next command that takes the lock;
/// `--clear` does it now, saving the record under `history/rescued/`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    example("mise dot operation", help = "Show the recorded operation"),
    example(
        "mise dot operation --clear",
        help = "Clear a record whose owner is gone"
    )
)]
pub(crate) struct DotfilesOperation {
    /// Clear the record, saving it under `history/rescued/`
    #[usage(long)]
    clear: bool,
}

impl DotfilesOperation {
    pub(crate) async fn run(self) -> Result<()> {
        let state_dir = local::root();
        if self.clear {
            match store::rescue_operation_marker_in(&state_dir)? {
                Some(path) => println!(
                    "cleared the history operation record (saved to {})",
                    path.display()
                ),
                None => println!("no history operation is recorded"),
            }
            return Ok(());
        }
        match store::read_marker_in(&state_dir)? {
            Some(marker) => {
                println!(
                    "operation: {} ({})",
                    marker.kind.as_str(),
                    marker.command
                );
                if let Some(pid) = marker.pid {
                    println!("pid: {pid}");
                }
                println!("started: {}", marker.started_at);
                println!("owner: {}", describe(&marker));
            }
            None => println!("no history operation is recorded"),
        }
        Ok(())
    }
}

fn describe(marker: &store::OperationMarker) -> &'static str {
    match owner::classify(marker) {
        owner::Owner::Live => "running",
        owner::Owner::SelfTree => "this process tree",
        owner::Owner::Dead => "gone",
    }
}
