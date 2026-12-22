use tokio::task::JoinSet;

use crate::process::ProcessService;

pub struct InfrastructureService;

impl InfrastructureService {
    pub async fn snapshot() -> Vec<String> {
        let hosts = crate::remote::ssh_config::parse_ssh_config().unwrap_or_default();
        let mut tasks = JoinSet::new();

        for (alias, entry) in hosts
            .into_iter()
            .filter(|(alias, _)| crate::remote::validate_ssh_alias(alias).is_ok())
            .take(30)
        {
            tasks.spawn(async move {
                let hostname = entry.hostname.as_deref().unwrap_or(&alias);
                let args = vec![
                    "-o".into(),
                    "ConnectTimeout=2".into(),
                    "-o".into(),
                    "BatchMode=yes".into(),
                    alias.clone(),
                    "true".into(),
                ];
                let reachable = ProcessService::output("ssh", &args, None)
                    .await
                    .map(|output| output.status.success())
                    .unwrap_or(false);
                format!(
                    "{} {} ({})",
                    if reachable { "OK" } else { "X" },
                    alias,
                    hostname
                )
            });
        }

        let mut lines = Vec::new();
        while let Some(result) = tasks.join_next().await {
            if let Ok(line) = result {
                lines.push(line);
            }
        }
        lines.sort();
        lines
    }
}
