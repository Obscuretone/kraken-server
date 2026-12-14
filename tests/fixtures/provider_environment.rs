use std::path::Path;
use std::process::Command;

pub const CREDENTIAL: &str = "kraken-synthetic-credential";

pub fn require_isolation(command: &mut Command, workspace: &Path) -> std::io::Result<()> {
    std::fs::write(workspace.join(".fixture-provider-environment"), [])?;
    let credentials = [
        "OPENAI_API_KEY",
        "OPENAI_ADMIN_KEY",
        "OPENAI_EXECUTOR_API_KEY",
        "CODEX_API_KEY",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
    ];
    command.env("KRAKEN_TEST_PROVIDER_ENVIRONMENT", "1")
        .envs(credentials.map(|name| (name, CREDENTIAL)));
    Ok(())
}
