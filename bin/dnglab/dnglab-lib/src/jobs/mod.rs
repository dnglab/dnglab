// SPDX-License-Identifier: LGPL-2.1-only
// Copyright 2021 Daniel Vogelbacher <daniel@chaospixel.com>

use async_trait::async_trait;
use std::fmt::Debug;

pub mod extractraw;
pub mod process_raw;
pub mod raw2dng;

#[async_trait]
pub trait Job: Clone + Debug + Send {
  type Output: Debug + Send;

  /// Execute the job
  async fn execute(&self) -> Self::Output;
}
