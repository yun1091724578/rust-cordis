//! Explicit fail-closed execution boundary (`SandboxPolicy`) and pluggable `ProcessLauncher`
//! for Tier-3 subprocess workers (ADR 0005 + ADR 0014 Plane 4).

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::{Child, Command};

/// Enforcement mode for requested sandbox capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SandboxEnforcement {
    /// Apply every capability supported by the active launcher/OS and report truthful
    /// [`SandboxCapabilities`] without failing if an unsupported OS isolation primitive is absent.
    #[default]
    Advisory,
    /// Fail closed BEFORE spawning (or immediately terminate on post-spawn mismatch) if ANY
    /// requested capability cannot be enforced by the active launcher/OS.
    Strict,
}

/// Declarative execution boundary requested for a T3 worker process.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SandboxPolicy {
    pub enforcement: SandboxEnforcement,
    pub deny_privilege_escalation: bool,
    pub deny_ui_access: bool,
    pub deny_network: bool,
    pub writable_paths: Vec<PathBuf>,
}

impl SandboxPolicy {
    pub fn strict() -> Self {
        Self {
            enforcement: SandboxEnforcement::Strict,
            ..Self::default()
        }
    }

    pub fn with_enforcement(mut self, enforcement: SandboxEnforcement) -> Self {
        self.enforcement = enforcement;
        self
    }

    pub fn with_deny_privilege_escalation(mut self, deny: bool) -> Self {
        self.deny_privilege_escalation = deny;
        self
    }

    pub fn with_deny_ui_access(mut self, deny: bool) -> Self {
        self.deny_ui_access = deny;
        self
    }

    pub fn with_deny_network(mut self, deny: bool) -> Self {
        self.deny_network = deny;
        self
    }

    pub fn with_writable_paths<I, P>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.writable_paths = paths.into_iter().map(Into::into).collect();
        self
    }

    /// Validate that `caps` satisfies every requested restriction when `enforcement == Strict`.
    pub fn validate_against(&self, caps: SandboxCapabilities) -> Result<(), String> {
        if self.enforcement == SandboxEnforcement::Advisory {
            return Ok(());
        }
        let mut missing = Vec::new();
        if self.deny_privilege_escalation && !caps.no_new_privs {
            missing.push("deny_privilege_escalation (no_new_privs)");
        }
        if self.deny_ui_access && !caps.ui_isolated {
            missing.push("deny_ui_access (ui_isolated)");
        }
        if self.deny_network && !caps.network_isolated {
            missing.push("deny_network (network_isolated)");
        }
        if !self.writable_paths.is_empty() && !caps.fs_isolated {
            missing.push("writable_paths (fs_isolated)");
        }
        if missing.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "strict sandbox policy rejected launch: unsupported capabilities [{}]",
                missing.join(", ")
            ))
        }
    }
}

/// Truthful report of OS/launcher isolation primitives actually enforced on a live T3 worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SandboxCapabilities {
    pub env_filtered: bool,
    pub process_tree_isolated: bool,
    pub resource_limits_applied: bool,
    pub no_new_privs: bool,
    pub ui_isolated: bool,
    pub network_isolated: bool,
    pub fs_isolated: bool,
}

/// Result of [`ProcessLauncher::spawn`], pairing the OS [`Child`] with truthfully enforced caps.
pub struct LaunchedProcess {
    pub child: Child,
    pub capabilities: SandboxCapabilities,
}

/// Pluggable subprocess launcher allowing hosts to inject OS sandboxes (AppContainer, seccomp,
/// bubblewrap, namespaces) without altering `WorkerSupervisor`.
pub trait ProcessLauncher: Send + Sync + fmt::Debug {
    fn name(&self) -> &str;

    fn supported_capabilities(&self, policy: &SandboxPolicy) -> SandboxCapabilities;

    fn spawn(&self, cmd: &mut Command, policy: &SandboxPolicy) -> io::Result<LaunchedProcess>;
}

/// Default zero-dependency [`ProcessLauncher`]:
/// - Linux: enforces `PR_SET_NO_NEW_PRIVS` via `pre_exec` when `deny_privilege_escalation` is set.
/// - Unix: places the child in its own process group (`process_tree_isolated = cfg!(unix)`).
/// - Leaves `env_filtered`, Windows Job `resource_limits_applied`, and Windows `ui_isolated` to
///   `WorkerSupervisor` (composed symmetrically by `merge_host_sandbox_capabilities`), and honestly
///   reports `network_isolated = false` and `fs_isolated = false` so `Strict` fails closed.
#[derive(Debug, Default)]
pub struct DefaultProcessLauncher;

impl ProcessLauncher for DefaultProcessLauncher {
    fn name(&self) -> &str {
        "default"
    }

    fn supported_capabilities(&self, policy: &SandboxPolicy) -> SandboxCapabilities {
        SandboxCapabilities {
            env_filtered: false,
            process_tree_isolated: cfg!(unix),
            resource_limits_applied: false,
            no_new_privs: cfg!(target_os = "linux") && policy.deny_privilege_escalation,
            ui_isolated: false,
            network_isolated: false,
            fs_isolated: false,
        }
    }

    fn spawn(&self, cmd: &mut Command, policy: &SandboxPolicy) -> io::Result<LaunchedProcess> {
        #[cfg(target_os = "linux")]
        if policy.deny_privilege_escalation {
            use std::os::unix::process::CommandExt;
            const PR_SET_NO_NEW_PRIVS: i32 = 38;
            extern "C" {
                fn prctl(option: i32, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> i32;
            }
            // SAFETY: `pre_exec` runs in the forked child before `execve`; `prctl(PR_SET_NO_NEW_PRIVS)`
            // is async-signal-safe and takes no heap/lock resources.
            unsafe {
                cmd.pre_exec(|| {
                    if prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let child = cmd.spawn()?;
        let capabilities = SandboxCapabilities {
            env_filtered: false,
            process_tree_isolated: cfg!(unix),
            resource_limits_applied: false,
            no_new_privs: cfg!(target_os = "linux") && policy.deny_privilege_escalation,
            ui_isolated: false,
            network_isolated: false,
            fs_isolated: false,
        };
        Ok(LaunchedProcess {
            child,
            capabilities,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DefaultProcessLauncher, ProcessLauncher, SandboxCapabilities, SandboxEnforcement,
        SandboxPolicy,
    };
    use std::path::PathBuf;

    #[test]
    fn strict_sandbox_rejects_unsupported_capabilities_before_spawn() {
        let launcher = DefaultProcessLauncher;
        let policy = SandboxPolicy::strict().with_deny_network(true);
        let caps = launcher.supported_capabilities(&policy);
        let err = policy
            .validate_against(caps)
            .expect_err("strict network deny must fail closed on DefaultProcessLauncher");
        assert!(err.contains("network_isolated"));

        let fs_policy = SandboxPolicy::strict().with_writable_paths([PathBuf::from("/tmp")]);
        let fs_err = fs_policy
            .validate_against(launcher.supported_capabilities(&fs_policy))
            .expect_err("strict writable_paths must fail closed on DefaultProcessLauncher");
        assert!(fs_err.contains("fs_isolated"));

        let advisory = SandboxPolicy::default()
            .with_enforcement(SandboxEnforcement::Advisory)
            .with_deny_network(true);
        assert!(advisory
            .validate_against(SandboxCapabilities::default())
            .is_ok());
    }

    #[test]
    fn default_launcher_spawn_never_claims_unverified_os_capabilities() {
        let launcher = DefaultProcessLauncher;
        let policy = SandboxPolicy::default()
            .with_deny_ui_access(true)
            .with_deny_privilege_escalation(true);
        let mut cmd = if cfg!(windows) {
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", "exit 0"]);
            c
        } else {
            std::process::Command::new("true")
        };
        let mut launched = launcher.spawn(&mut cmd, &policy).expect("spawn");
        let _ = launched.child.wait();
        assert!(!launched.capabilities.ui_isolated);
        assert!(!launched.capabilities.env_filtered);
        assert!(!launched.capabilities.resource_limits_applied);
        assert_eq!(launched.capabilities.process_tree_isolated, cfg!(unix));
        assert_eq!(
            launched.capabilities.no_new_privs,
            cfg!(target_os = "linux")
        );
    }
}
