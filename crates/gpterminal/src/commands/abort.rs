use std::process::ExitCode;

use super::sessions;
use crate::cli::abort::AbortArgs;
use crate::context::Ctx;

/// `abort <session>` is `sessions delete <session>` under its 3.x name.
pub async fn run(ctx: &Ctx, args: &AbortArgs) -> anyhow::Result<ExitCode> {
    sessions::delete(ctx, &args.session, args.yes).await
}
