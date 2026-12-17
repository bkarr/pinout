//! `[app.limits]` and `[app.env]` applied to pinout itself (spec §13.1,
//! H-3). Children inherit both unless their group says otherwise.
//!
//! Both are applied at §6.2 step 4: after validation and daemonizing,
//! before the async runtime starts. The environment in particular must not
//! change once other threads exist.

use pinout_core::plan::LimitsPlan;
use pinout_core::vars::value::Rendered;

use crate::os::sys::{self, Resource};

/// Sets pinout's own resource limits. A limit the plan does not mention is
/// left as it is.
///
/// # Errors
///
/// Which limit could not be set, and why (typically: above the hard limit
/// without the privilege to raise it).
pub fn apply_limits(limits: &LimitsPlan) -> Result<(), String> {
    for (name, resource, limit) in [
        ("core", Resource::Core, limits.core),
        ("stack", Resource::Stack, limits.stack),
        ("nofile", Resource::Nofile, limits.nofile),
    ] {
        if let Some(limit) = limit {
            sys::set_rlimit(resource, limit)
                .map_err(|e| format!("cannot set limit `{name}`: {e}"))?;
        }
    }
    Ok(())
}

/// Sets `[app.env]` in pinout's own environment.
///
/// # Errors
///
/// The process already has more than one thread (the environment cannot
/// be changed soundly then), or a name is not a valid variable name.
pub fn apply_env(env: &[(String, Rendered)]) -> Result<(), String> {
    sys::set_env_single_threaded(env.iter().map(|(k, v)| (k.as_str(), v.text.as_str())))
}

#[cfg(test)]
mod tests {
    use pinout_core::vars::eval::Limit;

    use super::*;

    /// verifies: H-3; spec: §13.1
    ///
    /// Lowering a soft limit is always allowed and is undone at the end;
    /// the hard limit is left alone, so the old value can be restored.
    #[test]
    fn limits_are_applied_to_pinout_itself() {
        let before = sys::get_rlimit(Resource::Core).unwrap();
        apply_limits(&LimitsPlan {
            core: Some(Limit::Value(0)),
            stack: None,
            nofile: None,
        })
        .unwrap();
        assert_eq!(sys::get_rlimit(Resource::Core).unwrap(), Limit::Value(0));
        apply_limits(&LimitsPlan {
            core: Some(before),
            ..LimitsPlan::default()
        })
        .unwrap();
        assert_eq!(sys::get_rlimit(Resource::Core).unwrap(), before);
        // Nothing to set is not an error.
        apply_limits(&LimitsPlan::default()).unwrap();
    }

    /// verifies: H-3; spec: §6.2
    ///
    /// The test harness runs tests on threads, so here the environment
    /// must be refused; the single-threaded case is covered through the
    /// binary, which applies `[app.env]` before it starts any thread.
    #[test]
    fn the_environment_is_not_touched_once_threads_exist() {
        let e = apply_env(&[("PINOUT_TEST_APPLY_ENV".into(), Rendered::plain("1"))]).unwrap_err();
        assert!(e.contains("threads"), "{e}");
        assert!(std::env::var_os("PINOUT_TEST_APPLY_ENV").is_none());
        assert!(sys::thread_count().unwrap() > 1);
    }
}
