//! Rendering a slot's plans (DESIGN §5.4, §7.2).
//!
//! A group whose instance scope needs no shell command
//! ([`InstanceEval::Inline`](crate::model::InstanceEval)) is rendered
//! inside the core, through the [`Host`] passed to
//! [`crate::Core::handle`]: only the environment, host name and pid are
//! asked for, so nothing blocks. A group with an instance-level shell or
//! file variable is rendered by the runtime, off the supervisor: the core
//! hands out an [`EvalJob`] holding a copy of the slot's scope chain, and
//! takes the result back in [`crate::Event::SlotEvaluated`].

use std::sync::Arc;

use crate::host::Host;
use crate::model::App;
use crate::plan::{
    Collector, LatePlan, LaunchOptions, LaunchPlan, late_plan, launch_plan, pin_scope,
};
use crate::vars::draws::Draws;
use crate::vars::eval::{Evaluator, FieldError, Mode};
use crate::vars::scope::{ScopeId, Scopes};

/// What an evaluation produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalKind {
    /// Pin the instance-level values of a new slot and render its launch
    /// plan.
    Launch,
    /// Render the parts that need the pid of the process just spawned.
    Late {
        /// The pid.
        pid: u32,
    },
}

/// The result of an evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvalResult {
    /// The launch plan, or why it could not be rendered.
    Launch(Result<Arc<LaunchPlan>, String>),
    /// The late plan, or why it could not be rendered.
    Late(Result<Arc<LatePlan>, String>),
}

fn message(errors: &[FieldError]) -> String {
    let parts: Vec<&str> = errors
        .iter()
        .filter(|e| !e.echo)
        .map(|e| e.message.as_str())
        .collect();
    if parts.is_empty() {
        "a value could not be evaluated".to_owned()
    } else {
        parts.join("; ")
    }
}

/// Evaluates against `scopes` directly.
pub(crate) fn evaluate(
    app: &App,
    scopes: &mut Scopes,
    draws: &Draws,
    host: &dyn Host,
    scope: ScopeId,
    kind: EvalKind,
) -> EvalResult {
    if let EvalKind::Late { pid } = kind {
        scopes.bind_pid(scope, Some(pid));
    }
    let mut ev = Evaluator::new(app, scopes, draws, host, Mode::Real);
    let mut c = Collector::new(&mut ev);
    match kind {
        EvalKind::Launch => {
            pin_scope(&mut c, scope);
            let plan = launch_plan(&mut c, scope, LaunchOptions::default());
            EvalResult::Launch(match (c.finish(()), plan) {
                (Ok(()), Some(p)) if p.complete => Ok(Arc::new(p)),
                (Ok(()), _) => Err("the launch plan could not be rendered".to_owned()),
                (Err(e), _) => Err(message(&e)),
            })
        }
        EvalKind::Late { .. } => {
            let plan = late_plan(&mut c, scope);
            EvalResult::Late(match (c.finish(()), plan) {
                (Ok(()), Some(p)) if p.complete => Ok(Arc::new(p)),
                (Ok(()), _) => Err("checks, actions and steps could not be rendered".to_owned()),
                (Err(e), _) => Err(message(&e)),
            })
        }
    }
}

/// An evaluation to run off the supervisor.
#[derive(Debug, Clone)]
pub struct EvalJob {
    pub(crate) app: Arc<App>,
    pub(crate) scopes: Scopes,
    pub(crate) draws: Draws,
    pub(crate) scope: ScopeId,
    pub(crate) kind: EvalKind,
    /// Version of the group definition the job renders.
    pub(crate) def_ver: u128,
}

impl EvalJob {
    /// What the job evaluates.
    #[must_use]
    pub const fn kind(&self) -> EvalKind {
        self.kind
    }

    /// Runs the evaluation. Shell variables run through `host` and may
    /// block for their timeouts, which is why this is not done by the
    /// core.
    #[must_use]
    pub fn run(mut self, host: &dyn Host) -> EvalDone {
        let result = evaluate(
            &self.app,
            &mut self.scopes,
            &self.draws,
            host,
            self.scope,
            self.kind,
        );
        EvalDone {
            scopes: self.scopes,
            scope: self.scope,
            def_ver: self.def_ver,
            result,
        }
    }
}

/// The outcome of an [`EvalJob`]: the result, and the slot's scope with
/// the values pinned on the way.
#[derive(Debug, Clone)]
pub struct EvalDone {
    pub(crate) scopes: Scopes,
    pub(crate) scope: ScopeId,
    pub(crate) def_ver: u128,
    /// The result.
    pub result: EvalResult,
}
