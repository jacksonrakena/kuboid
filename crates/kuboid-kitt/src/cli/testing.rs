//! A scripted [`Runner`] for tests: no process is ever started.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::{CommandSpec, RawOutput, RunError, Runner};
use crate::lock;

pub(crate) const ATLAS: &str = "/fake/bin/atlas";

pub(crate) enum Reply {
    Output(RawOutput),
    /// Never finishes (exercises the timeout).
    Hang,
    SpawnError(&'static str),
}

/// Exit status 0 with `stdout`.
pub(crate) fn ok(stdout: impl Into<String>) -> Reply {
    Reply::Output(RawOutput { status: Some(0), stdout: stdout.into().into_bytes(), stderr: Vec::new() })
}

pub(crate) fn exit(status: i32, stdout: &str, stderr: &str) -> Reply {
    Reply::Output(RawOutput { status: Some(status), stdout: stdout.into(), stderr: stderr.into() })
}

type Respond = dyn Fn(&CommandSpec, usize) -> Reply + Send + Sync;

pub(crate) struct FakeRunner {
    calls: Mutex<Vec<CommandSpec>>,
    respond: Box<Respond>,
}

impl FakeRunner {
    /// `respond` receives the spec and how many calls were made before this one.
    pub(crate) fn new(respond: impl Fn(&CommandSpec, usize) -> Reply + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self { calls: Mutex::default(), respond: Box::new(respond) })
    }

    /// A runner that fails the test's expectations if anything is run.
    pub(crate) fn unused() -> Arc<Self> {
        Self::new(|_, _| Reply::SpawnError("nothing should have been run"))
    }

    pub(crate) fn calls(&self) -> Vec<CommandSpec> {
        lock(&self.calls).clone()
    }

    /// Argument vectors of the calls to `atlas kitt agent <subcommand>`.
    pub(crate) fn calls_to(&self, subcommand: &str) -> Vec<Vec<String>> {
        self.calls().into_iter().filter(|spec| subcommand_of(spec) == subcommand).map(|spec| spec.args).collect()
    }
}

/// The `<verb-noun>` in `kitt agent <verb-noun> ...`.
pub(crate) fn subcommand_of(spec: &CommandSpec) -> &str {
    spec.args.get(2).map(String::as_str).unwrap_or_default()
}

#[async_trait]
impl Runner for FakeRunner {
    async fn run(&self, spec: &CommandSpec) -> Result<RawOutput, RunError> {
        let index = {
            let mut calls = lock(&self.calls);
            calls.push(spec.clone());
            calls.len() - 1
        };
        match (self.respond)(spec, index) {
            Reply::Output(output) => Ok(output),
            Reply::Hang => std::future::pending().await,
            Reply::SpawnError(reason) => Err(RunError::Failed(reason.to_owned())),
        }
    }
}
