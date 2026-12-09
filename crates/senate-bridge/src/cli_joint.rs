use super::*;
use senate_core::joint::JointInfo;

#[derive(Subcommand)]
pub(super) enum JointCmd {
    #[command(about = cli_help::locale().pick("授权跨委员会协作。","Authorize collaboration between committees."))]
    Open {
        #[arg(help = cli_help::locale().pick("联席委员会名称。", "Joint committee name."))]
        name: CommitteeId,
        #[arg(long, required=true, value_delimiter=',', add = ArgValueCandidates::new(completion::committees),help=cli_help::locale().pick("逗号分隔的委员会。","Comma-separated member committees."))]
        committees: Vec<CommitteeId>,
        #[arg(long, default_value="execute",value_parser=["execute","discuss"], help=cli_help::locale().pick("允许的消息范围。","Permitted message scope."))]
        scope: String,
        #[arg(long,default_value="chairs",value_parser=["chairs","all"],help=cli_help::locale().pick("可发送消息的成员。","Members who may send messages."))]
        participants: String,
        #[arg(long, conflicts_with="no_expiry", help=cli_help::locale().pick("有效期（默认 7d）。","Duration of the mandate (default 7d)."))]
        ttl: Option<String>,
        #[arg(long, help=cli_help::locale().pick("一直有效，直到解散。","Keep active until dissolved."))]
        no_expiry: bool,
        #[arg(long, help=cli_help::locale().pick("一行说明此授权的目标。","One line on what the mandate is for."))]
        goal: Option<String>,
    },
    #[command(about = cli_help::locale().pick("列出所有授权及有效状态。","List all mandates and their status."))]
    List,
    #[command(about = cli_help::locale().pick("撤销联席授权。","Revoke a joint mandate."))]
    Dissolve {
        #[arg(add = ArgValueCandidates::new(completion::joints))]
        #[arg(help = cli_help::locale().pick("联席委员会名称。", "Joint committee name."))]
        name: CommitteeId,
        #[arg(long, help=cli_help::locale().pick("结果总结，记入每个成员委员会的日志。","Outcome summary, recorded in each member committee's log."))]
        summary: Option<String>,
    },
}

pub(super) fn run(action: JointCmd, paths: &Paths, locale: Locale) -> anyhow::Result<()> {
    let rt = runtime(false)?;
    let request = match action {
        JointCmd::Open {
            name,
            committees,
            scope,
            participants,
            ttl,
            no_expiry,
            goal,
        } => {
            let duration = (!no_expiry).then(|| ttl.as_deref().unwrap_or("7d"));
            Request::Joint(crate::ipc::JointRequest::Open {
                mandate: crate::joint::mandate(
                    name,
                    committees,
                    &scope,
                    &participants,
                    duration,
                    goal,
                    locale,
                )
                .map_err(anyhow::Error::msg)?,
            })
        }
        JointCmd::Dissolve { name, summary } => {
            Request::Joint(crate::ipc::JointRequest::Dissolve { name, summary })
        }
        JointCmd::List => {
            let rows: Vec<JointInfo> = rt.block_on(daemon_call(
                paths,
                &Request::Joint(crate::ipc::JointRequest::List {
                    session: Default::default(),
                }),
            ))?;
            if rows.is_empty() {
                println!(
                    "{}",
                    locale.pick("没有联席委员会。", "No joint committees.")
                );
            }
            for row in rows {
                println!("{}", crate::joint::describe(&row, locale));
            }
            return Ok(());
        }
    };
    let row = rt.block_on(daemon_call(paths, &request))?;
    println!("{}", crate::joint::describe(&row, locale));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_cli_defaults_and_mutually_exclusive_expiries() {
        let args = [
            "senate",
            "committee",
            "joint",
            "open",
            "review",
            "--committees",
            "a,b",
        ];
        let cli = Cli::try_parse_from(args).expect("open command");
        let Some(Cmd::Committee {
            action:
                Some(CommitteeCmd::Joint {
                    action:
                        JointCmd::Open {
                            committees,
                            scope,
                            participants,
                            ttl,
                            no_expiry,
                            ..
                        },
                }),
        }) = cli.command
        else {
            panic!("expected joint open")
        };
        assert_eq!(
            committees
                .iter()
                .map(CommitteeId::as_str)
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(scope, "execute");
        assert_eq!(participants, "chairs");
        assert!(ttl.is_none() && !no_expiry);
        assert!(Cli::try_parse_from(args.into_iter().chain(["--no-expiry"])).is_ok());
        assert!(
            Cli::try_parse_from(args.into_iter().chain(["--ttl", "1d", "--no-expiry"])).is_err()
        );
    }

    #[test]
    fn open_takes_a_goal_and_dissolve_a_summary() {
        let cli = Cli::try_parse_from([
            "senate",
            "committee",
            "joint",
            "open",
            "review",
            "--committees",
            "a,b",
            "--goal",
            "Ship v2 together",
        ])
        .expect("open with goal");
        let Some(Cmd::Committee {
            action:
                Some(CommitteeCmd::Joint {
                    action: JointCmd::Open { goal, .. },
                }),
        }) = cli.command
        else {
            panic!("expected joint open")
        };
        assert_eq!(goal.as_deref(), Some("Ship v2 together"));
        let cli = Cli::try_parse_from([
            "senate",
            "committee",
            "joint",
            "dissolve",
            "review",
            "--summary",
            "Shipped.",
        ])
        .expect("dissolve with summary");
        let Some(Cmd::Committee {
            action:
                Some(CommitteeCmd::Joint {
                    action: JointCmd::Dissolve { summary, .. },
                }),
        }) = cli.command
        else {
            panic!("expected joint dissolve")
        };
        assert_eq!(summary.as_deref(), Some("Shipped."));
    }
}
