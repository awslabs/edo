use std::collections::HashMap;

use crate::Args;
use crate::Result;
use crate::error;
use clap::Parser;
use edo::context::LockMode;
use snafu::ensure;

#[derive(Parser, Debug, Clone)]
#[clap(version, about = "Re-resolve dependencies and rewrite the edo lock", long_about = None)]
pub struct Update {}

impl Update {
    pub async fn run(&self, args: Args) -> Result<()> {
        // Update always re-resolves and stores, so it can repair a corrupt lock.
        ensure!(args.lock_mode.is_none(), error::LockModeWithUpdateSnafu);
        let _ = super::create_context(&args, None, HashMap::default(), LockMode::Update).await?;
        Ok(())
    }
}
