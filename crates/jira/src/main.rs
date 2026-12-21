use ws_jira::{config::Config, router, Integration, Jira, Workspaces};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let env = |name: &str| std::env::var(name).ok();
    let path = env("JIRA_CONFIG").unwrap_or_else(|| "./jira.config.json".into());
    let json = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read Jira config {path}: {e}"))?;
    let config = Config::parse(&json)?;
    let token = config.token.resolve(&env)?;
    let webhook_secret = config.webhook_secret.resolve(&env)?;
    let account_id = Jira::new(&format!("https://{}", config.site))?
        .account_id(&config.user, &token)
        .await
        .map_err(|e| format!("cannot look up the Jira user {}: {e}", config.user))?;
    let workspaces = Workspaces::new(
        &env("WORKSPACES_URL").unwrap_or_else(|| "http://127.0.0.1:8080".into()),
        env("WORKSPACES_API_TOKEN"),
    )?;
    let address: std::net::SocketAddr = format!(
        "{}:{}",
        env("JIRA_HOST").unwrap_or_else(|| "127.0.0.1".into()),
        env("JIRA_PORT").unwrap_or_else(|| "8091".into())
    )
    .parse()
    .map_err(|_| "JIRA_HOST:JIRA_PORT must be a valid socket address")?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    eprintln!("Jira integration listening on {}", listener.local_addr()?);
    axum::serve(
        listener,
        router(Integration {
            config,
            account_id,
            workspaces,
            webhook_secret,
        }),
    )
    .with_graceful_shutdown(async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            eprintln!("Jira integration shutdown signal failed: {error}");
        }
    })
    .await?;
    Ok(())
}
