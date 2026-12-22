//! Appointment requests and Speaker decisions. The daemon enforces the runtime switch.
use super::*;
use ipc::{AppointmentAction as Action, AppointmentDecision as Decision, AppointmentRole as Role};

#[derive(Subcommand)]
pub(super) enum Commands {
    #[command(about = cli_help::locale().pick("申请或审阅任命。", "Request or review appointments."))]
    Appointment {
        #[command(subcommand)]
        action: Operation,
    },
}

#[derive(Subcommand)]
pub(super) enum Operation {
    #[command(about = cli_help::locale().pick("申请管理委员会或担任主席。", "Manage committees or chair one."))]
    Request {
        #[arg(long, help = cli_help::locale().pick("申请担任一个委员会的主席。", "Request the chair of one committee."))]
        chair: bool,
        #[arg(required = true, help = cli_help::locale().pick("委员会名称。", "Committee names."))]
        committees: Vec<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("附上单独显示的说明。", "Include a separately displayed note."))]
        note: Option<String>,
    },
    #[command(about = cli_help::locale().pick("由秘书任命或更换所管委员会的主席。", "Appoint or replace a chair, as a secretary of the committee."))]
    Chair {
        #[arg(help = cli_help::locale().pick("委员会名称。", "Committee you manage."))]
        committee: CommitteeId,
        #[arg(help = cli_help::locale().pick("担任主席的成员名。", "Senator who will chair it."))]
        senator: senate_core::SenatorName,
        #[arg(long, help = cli_help::locale().pick("重试时使用出错信息中的 ID。", "To retry, the ID its error named."))]
        id: Option<EventId>,
    },
    #[command(about = cli_help::locale().pick("查看本会话的申请。", "Check your session’s request."))]
    Status {
        #[arg(help = cli_help::locale().pick("申请 ID。", "Request ID."))]
        id: EventId,
    },
    #[command(about=cli_help::locale().pick("撤销一个或全部委员会的秘书任命。","Remove a secretary from one committee or all committees."))]
    Remove {
        #[arg(help = cli_help::locale().pick("秘书的成员名。", "Senator serving as secretary."))]
        senator: senate_core::SenatorName,
        #[arg(required_unless_present = "all", conflicts_with = "all", help = cli_help::locale().pick("撤任的委员会。", "Committee to remove from the scope."))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("撤销全部秘书任命。", "Remove this secretary from every committee."))]
        all: bool,
    },
    #[command(about = cli_help::locale().pick("列出待处理的申请。", "List pending requests."))]
    List,
    #[command(about = cli_help::locale().pick("查看申请或已记录的答复。", "Show the request or its recorded result."))]
    Show {
        #[arg(help = cli_help::locale().pick("申请 ID。", "Request ID."))]
        id: EventId,
    },
    #[command(about = cli_help::locale().pick("同意任命。", "Approve the appointment."))]
    Approve {
        #[arg(help = cli_help::locale().pick("申请 ID。", "Request ID."))]
        id: EventId,
    },
    #[command(about = cli_help::locale().pick("拒绝任命。", "Refuse the appointment."))]
    Refuse {
        #[arg(help = cli_help::locale().pick("申请 ID。", "Request ID."))]
        id: EventId,
    },
    #[command(about = cli_help::locale().pick("允许被拒的会话再次申请。", "Allow a refused session to ask again."))]
    AllowRetry {
        #[arg(help = cli_help::locale().pick("申请 ID。", "Request ID."))]
        id: EventId,
    },
}

impl Operation {
    fn request(self, session: SessionSelector) -> Request {
        let action = match self {
            Self::Remove {
                senator, committee, ..
            } => Action::Desk {
                decision: Decision::ReviewRemoval { senator, committee },
            },
            Self::Request {
                chair,
                committees,
                note,
            } => Action::Request {
                role: if chair { Role::Chair } else { Role::Secretary },
                committees,
                note,
            },
            Self::Chair {
                committee,
                senator,
                id,
            } => Action::Chair {
                id: id.unwrap_or_else(EventId::new),
                committee,
                senator,
            },
            Self::Status { id } => Action::Status { id },
            Self::List => Action::Desk {
                decision: Decision::List,
            },
            Self::Show { id } => Action::Desk {
                decision: Decision::Show { id },
            },
            Self::Approve { id } => Action::Desk {
                decision: Decision::Approve { id },
            },
            Self::Refuse { id } => Action::Desk {
                decision: Decision::Refuse { id },
            },
            Self::AllowRetry { id } => Action::Desk {
                decision: Decision::AllowRetry { id },
            },
        };
        match action {
            Action::Desk { decision } if session == SessionSelector::default() => {
                Request::AppointmentDesk { decision }
            }
            _ => Request::Appointment { session, action },
        }
    }
}

pub(super) fn run(Commands::Appointment { action }: Commands) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    runtime(false)?.block_on(async {
        let session = ipc::caller_selector(&paths.socket()).await?;
        if matches!(action, Operation::Chair { .. }) {
            if session == SessionSelector::default() {
                anyhow::bail!(
                    "{}",
                    cli_help::locale().pick(
                        "此命令供秘书的会话使用。本人请用 `senate senator chair`。",
                        "This command is for a secretary's session. As the person, use `senate senator chair`.",
                    )
                );
            }
            let request = action.request(session);
            let Request::Appointment {
                action: Action::Chair { id, .. },
                ..
            } = &request
            else {
                unreachable!("a chair operation makes a chair action");
            };
            let info: senate_core::api::ChairInfo =
                daemon_call(&paths, &request).await.map_err(|e| {
                    e.context(cli_help::locale().pick(
                        format!("若要重试，请加 --id {id}"),
                        format!("To retry, add --id {id}"),
                    ))
                })?;
            println!("{}", ipc::chair_authority(&info, cli_help::locale()));
            return Ok(());
        }
        let removal = matches!(action, Operation::Remove { .. });
        let cards: Vec<ipc::AppointmentCard> =
            daemon_call(&paths, &action.request(session.clone())).await?;
        if removal
            && let [card] = cards.as_slice()
            && card.removal
        {
            eprintln!("{}", card.question);
            let result: Vec<ipc::AppointmentCard> = daemon_call(
                &paths,
                &Operation::Approve {
                    id: card.id.clone(),
                }
                .request(session),
            )
            .await?;
            return print_json(&result);
        }
        print_json(&cards)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn appointment_preserves_session_identity_and_requires_an_explicit_removal_target() {
        assert!(Cli::try_parse_from(["senate", "appointment", "list"]).is_ok());
        assert!(Cli::try_parse_from(["senate", "appointment", "remove", "worker"]).is_err());
        for target in ["--all", "senate"] {
            assert!(
                Cli::try_parse_from(["senate", "appointment", "remove", "worker", target]).is_ok()
            );
        }
        for retry in [&[][..], &["--id", "01MAF9MTJMZAC6JX16K62K4NTW"]] {
            let line = ["senate", "appointment", "chair", "api", "lead"];
            assert!(Cli::try_parse_from(line.iter().chain(retry)).is_ok());
        }
        let command = Commands::augment_subcommands(clap::Command::new("senate"));
        let matches = command
            .try_get_matches_from([
                "senate",
                "appointment",
                "request",
                "senate",
                "sins",
                "agentamer",
            ])
            .unwrap();
        let Commands::Appointment { action } = Commands::from_arg_matches(&matches).unwrap();
        let session = SessionSelector {
            session_id: Some("test".into()),
            claude_pid: None,
        };
        assert!(
            matches!(action.request(session.clone()),Request::Appointment{action:Action::Request{committees,..},..} if committees.len()==3)
        );
        assert!(matches!(
            Operation::Approve { id: EventId::new() }.request(session),
            Request::Appointment {
                action: Action::Desk { .. },
                ..
            }
        ));
    }
}
