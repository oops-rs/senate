//! Omit the entire subcommand, including completions and direct parsing,
//! until the appointment writer is available.
use super::*;
use ipc::{AppointmentAction as Action, AppointmentDecision as Decision, AppointmentRole as Role};

pub(super) struct Available(Commands);

impl FromArgMatches for Available {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        Commands::from_arg_matches(matches).map(Self)
    }
    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        self.0.update_from_arg_matches(matches)
    }
}
impl Subcommand for Available {
    fn augment_subcommands(cmd: clap::Command) -> clap::Command {
        if ipc::APPOINTMENTS_ENABLED {
            Commands::augment_subcommands(cmd)
        } else {
            cmd
        }
    }
    fn augment_subcommands_for_update(cmd: clap::Command) -> clap::Command {
        if ipc::APPOINTMENTS_ENABLED {
            Commands::augment_subcommands_for_update(cmd)
        } else {
            cmd
        }
    }
    fn has_subcommand(name: &str) -> bool {
        ipc::APPOINTMENTS_ENABLED && Commands::has_subcommand(name)
    }
}

#[derive(Subcommand)]
enum Commands {
    #[command(about = cli_help::locale().pick("申请或审阅任命。", "Request or review appointments."))]
    Appointment {
        #[command(subcommand)]
        action: Operation,
    },
}

#[derive(Subcommand)]
enum Operation {
    #[command(about = cli_help::locale().pick("申请管理委员会或担任主席。", "Manage committees or chair one."))]
    Request {
        #[arg(long, help = cli_help::locale().pick("申请担任一个委员会的主席。", "Request the chair of one committee."))]
        chair: bool,
        #[arg(required = true, help = cli_help::locale().pick("委员会名称。", "Committee names."))]
        committees: Vec<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("附上单独显示的说明。", "Include a separately displayed note."))]
        note: Option<String>,
    },
    #[command(about = cli_help::locale().pick("查看本会话的申请。", "Check your session’s request."))]
    Status {
        #[arg(help = cli_help::locale().pick("申请 ID。", "Request ID."))]
        id: EventId,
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
            Self::Request {
                chair,
                committees,
                note,
            } => Action::Request {
                role: if chair { Role::Chair } else { Role::Secretary },
                committees,
                note,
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

pub(super) fn run(Available(Commands::Appointment { action }): Available) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    runtime(false)?.block_on(async {
        let session = ipc::caller_selector(&paths.socket()).await?;
        let cards: Vec<ipc::AppointmentCard> =
            daemon_call(&paths, &action.request(session)).await?;
        print_json(&cards)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn appointment_is_absent_and_the_future_command_preserves_session_identity() {
        assert!(Cli::try_parse_from(["senate", "appointment", "list"]).is_err());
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
