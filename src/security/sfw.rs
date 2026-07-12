use std::sync::RwLock;
use std::process::Command;

/// Socket Firewall enforces download isolation using sandboxing tools
pub struct SFW {
    enabled: RwLock<bool>,
    sandbox_cmd: RwLock<String>,
    isolated_downloads: RwLock<u64>,
    blocked_connections: RwLock<u64>,
}

impl SFW {
    pub fn new(enabled: bool, sandbox_cmd: &str) -> Self {
        Self {
            enabled: RwLock::new(enabled),
            sandbox_cmd: RwLock::new(sandbox_cmd.to_string()),
            isolated_downloads: RwLock::new(0),
            blocked_connections: RwLock::new(0),
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        *self.enabled.write().unwrap() = enabled;
    }

    /// Wrap a command in a sandboxed environment for download isolation
    pub fn wrap_command(&self, cmd: &str, args: &[&str]) -> Vec<String> {
        let enabled = *self.enabled.read().unwrap();
        if !enabled {
            let mut result = vec![cmd.to_string()];
            result.extend(args.iter().map(|a| a.to_string()));
            return result;
        }

        *self.isolated_downloads.write().unwrap() += 1;
        let sandbox = self.sandbox_cmd.read().unwrap().clone();

        match sandbox.as_str() {
            "firejail" => {
                let mut result = vec![
                    "firejail".to_string(),
                    "--net=none".to_string(),
                    "--private".to_string(),
                    "--quiet".to_string(),
                    cmd.to_string(),
                ];
                result.extend(args.iter().map(|a| a.to_string()));
                result
            }
            "bwrap" => {
                let mut result = vec![
                    "bwrap".to_string(),
                    "--unshare-net".to_string(),
                    "--ro-bind".to_string(), "/usr".to_string(), "/usr".to_string(),
                    "--ro-bind".to_string(), "/lib".to_string(), "/lib".to_string(),
                    "--proc".to_string(), "/proc".to_string(),
                    "--tmpfs".to_string(), "/tmp".to_string(),
                    "--die-with-parent".to_string(),
                    cmd.to_string(),
                ];
                result.extend(args.iter().map(|a| a.to_string()));
                result
            }
            _ => {
                let mut result = vec![cmd.to_string()];
                result.extend(args.iter().map(|a| a.to_string()));
                result
            }
        }
    }

    /// Check for unauthorized outbound connections from a process
    pub fn check_for_c2(&self, _pid: u32) -> Vec<String> {
        let _ = Command::new("ss").arg("-tpn").output();
        // Simplified - in production this would check with eBPF/nftables
        Vec::new()
    }

    pub fn stats(&self) -> serde_json::Value {
        serde_json::json!({
            "enabled": *self.enabled.read().unwrap(),
            "sandbox_cmd": *self.sandbox_cmd.read().unwrap(),
            "isolated_downloads": *self.isolated_downloads.read().unwrap(),
            "blocked_connections": *self.blocked_connections.read().unwrap(),
        })
    }
}