use crate::OutputMode;
use agt_runtime::token_usage::{UsageFilter, UsageRow};
use anyhow::Result;
use clap::{Args, Subcommand};
use std::path::Path;

#[derive(Debug, Subcommand)]
pub(crate) enum UsageCommand {
    /// Summarize token usage per Agent (separating execution, auto-judgment, and compaction)
    Summary(UsageArgs),
    /// List recent token usage records
    List(UsageArgs),
}

#[derive(Debug, Args)]
pub(crate) struct UsageArgs {
    #[arg(long)]
    agent: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    conversation: Option<String>,
    #[arg(long)]
    run: Option<String>,
    #[arg(long)]
    purpose: Option<String>,
    #[arg(long)]
    since_ms: Option<i64>,
    #[arg(long)]
    until_ms: Option<i64>,
    #[arg(long)]
    missing_only: bool,
    #[arg(long, default_value_t = 50)]
    limit: usize,
}

impl UsageArgs {
    fn to_filter(&self) -> UsageFilter {
        UsageFilter {
            agent: self.agent.clone(),
            model: self.model.clone(),
            conversation: self.conversation.clone(),
            run_id: self.run.clone(),
            purpose: self.purpose.clone(),
            since_ms: self.since_ms,
            until_ms: self.until_ms,
            missing_only: self.missing_only,
            limit: Some(self.limit),
        }
    }
}

pub(crate) fn dispatch(command: UsageCommand, home: &Path, output: OutputMode) -> Result<()> {
    match command {
        UsageCommand::Summary(args) => {
            let value = agt_runtime::token_usage::summary(home, &args.to_filter())?;
            if matches!(output, OutputMode::Json | OutputMode::Jsonl) {
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                let agents: Vec<UsageRow> = serde_json::from_value(value["agents"].clone())?;
                let total: UsageRow = serde_json::from_value(value["total"].clone())?;
                println!(
                    "{:<24} {:>10} {:>10} {:>10} {:>10} {:>10} {:>9}",
                    "AGENT", "EXEC", "JUDGE", "COMPACT", "MIXED", "TOTAL", "COVERAGE"
                );
                for row in agents.iter().chain(std::iter::once(&total)) {
                    let units = row.request_count + row.turn_count;
                    let reported = row.reported_requests + row.reported_turns;
                    let coverage = (reported * 100)
                        .checked_div(units)
                        .map_or_else(|| "—".to_owned(), |pct| format!("{pct}%"));
                    let total_label = row
                        .total_tokens
                        .map_or_else(|| "—".to_owned(), |n| n.to_string());
                    println!(
                        "{:<24} {:>10} {:>10} {:>10} {:>10} {:>10} {:>9}",
                        row.agent_ref,
                        row.execution_tokens,
                        row.judgment_tokens,
                        row.compaction_tokens,
                        row.mixed_tokens,
                        total_label,
                        coverage
                    );
                }
            }
            Ok(())
        }
        UsageCommand::List(args) => {
            let rows = agt_runtime::token_usage::list(home, &args.to_filter())?;
            if matches!(output, OutputMode::Json | OutputMode::Jsonl) {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for row in rows {
                    println!(
                        "{} {:<20} {:<14} {:<10} total={} {}",
                        row["started_ms"],
                        row["agent_ref"].as_str().unwrap_or(""),
                        row["purpose"].as_str().unwrap_or(""),
                        row["outcome"].as_str().unwrap_or(""),
                        row["total"]
                            .as_i64()
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "—".into()),
                        row["model_ref"].as_str().unwrap_or("")
                    );
                }
            }
            Ok(())
        }
    }
}
