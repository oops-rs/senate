//! `senate setup node`: make this machine a compute node of a control
//! plane, and show how it stands.

use anyhow::Context;
use clap::Subcommand;

use crate::BridgeConfig;
use crate::config::{NodeConfig, join_node};
use crate::ipc::{MachinesReply, Request, StatusReply};
use crate::paths::Paths;
use crate::remote::{self, Client};
use senate_core::Name;

#[derive(Subcommand)]
pub(super) enum Command {
    /// Join a control plane / 加入控制面
    Join {
        /// Host or host:port / 主机或主机加端口
        address: String,
        /// The control plane's name here (its paired machine profile).
        #[arg(long, default_value = "hub")]
        name: Name,
        /// This machine's name on the control plane (default: its
        /// [remote] machine_name, else its host name).
        #[arg(long)]
        device: Option<Name>,
        /// Another host:port the control plane answers at, tried when its
        /// paired address does not connect (repeatable).
        #[arg(long = "address", value_name = "HOST:PORT")]
        addresses: Vec<String>,
        /// Remove this machine's own [local] Senate from senate.toml.
        #[arg(long)]
        replace_local: bool,
    },
    /// Show whether this machine is a compute node and its connection.
    Status {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

pub(super) fn run(command: Command) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    match command {
        Command::Join {
            address,
            name,
            device,
            addresses,
            replace_local,
        } => join(&paths, address, name, device, addresses, replace_local),
        Command::Status { json } => status(&paths, json),
    }
}

fn join(
    paths: &Paths,
    address: String,
    hub: Name,
    device: Option<Name>,
    addresses: Vec<String>,
    replace_local: bool,
) -> anyhow::Result<()> {
    let locale = BridgeConfig::locale_at(&paths.config());
    let config_path = paths.config();
    let text = std::fs::read_to_string(&config_path).with_context(|| {
        format!(
            "{} is missing: write it with `person = \"<your handle>\"` (as on the control plane) first",
            config_path.display()
        )
    })?;
    let node = NodeConfig {
        hub: hub.clone(),
        addresses,
    };
    let device = device.unwrap_or_else(|| {
        remote::local_machine_name(paths)
            .parse()
            .unwrap_or_else(|_| hub.clone())
    });
    let changes_name = remote::local_machine_name(paths) != device.as_str();
    // Everything that would refuse the file, before anything is paired.
    let joined = join_node(&text, &node, changes_name.then_some(&device), replace_local)
        .map_err(anyhow::Error::msg)?;
    node.validate(
        &Default::default(),
        &BridgeConfig::new("", "", device.clone()),
    )
    .map_err(anyhow::Error::msg)?;
    let rt = super::runtime(false)?;
    let (_, count) = rt
        .block_on(Client::join(
            paths,
            &hub,
            device.clone(),
            &address,
            &super::remote_cli::password(locale)?,
            remote::DeviceKind::Node,
        ))
        .map_err(|error| super::remote_cli::join_error(error, locale))?;
    (|| -> anyhow::Result<()> {
        use std::io::Write;
        let mut temp=tempfile::NamedTempFile::new_in(paths.home())?;
        temp.write_all(joined.as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist(&config_path)?;
        Ok(())
    })().context(locale.pick("控制面已接受，但本机配置保存失败。请重新加入。","The control plane accepted this device, but saving the local configuration failed. Join again to fix it."))?;
    if let Some(at) = remote::key_location(paths, Some(&hub)) {
        println!(
            "{}",
            locale.pick(
                format!("本机用于 {hub} 的私钥保存在：{at}"),
                format!("This machine's private key for {hub} is kept in {at}.")
            )
        );
    }
    println!(
        "{}",
        locale.pick(
            format!(
                "已作为 {device} 加入控制面 {hub}（替换了 {} 个配对）。重启 senated 以节点模式运行：senate setup service restart",
                count
            ),
            format!(
                "Joined control plane {hub} as {device} (replaced {} pairing(s)). Restart senated to run as its node: senate setup service restart",
                count
            ),
        )
    );
    Ok(())
}

#[derive(serde::Serialize)]
struct NodeView {
    node_mode: bool,
    hub: Option<String>,
    addresses: Vec<String>,
    machine: String,
    daemon_running: bool,
    connected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    machines: Option<MachinesReply>,
}

fn status(paths: &Paths, json: bool) -> anyhow::Result<()> {
    let node = NodeConfig::load(&paths.config())?;
    let rt = super::runtime(false)?;
    let status: Option<StatusReply> = rt
        .block_on(super::daemon_call(paths, &Request::Status))
        .ok();
    let machines: Option<MachinesReply> = status.as_ref().and_then(|_| {
        rt.block_on(super::daemon_call(paths, &Request::Machines))
            .ok()
    });
    let live = status.as_ref().and_then(|status| status.node.clone());
    let view = NodeView {
        node_mode: node.is_some(),
        hub: node.as_ref().map(|node| node.hub.to_string()),
        addresses: node
            .as_ref()
            .map(|node| node.addresses.clone())
            .unwrap_or_default(),
        machine: live.as_ref().map_or_else(
            || remote::local_machine_name(paths),
            |live| live.machine.clone(),
        ),
        daemon_running: status.is_some(),
        connected: live.as_ref().map(|live| live.connected),
        machines,
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&view)?);
        return Ok(());
    }
    print!("{}", render(&view));
    Ok(())
}

fn render(view: &NodeView) -> String {
    let mut out = String::new();
    let Some(hub) = &view.hub else {
        out.push_str("Node mode: off (no [node] in senate.toml)\n");
        out.push_str(&format!("This machine: {}\n", view.machine));
        out.push_str("Join a control plane: senate setup node join <host:port> --name <hub>\n");
        return out;
    };
    out.push_str(&format!("Node mode: on, control plane {hub}\n"));
    out.push_str(&format!("This machine: {}\n", view.machine));
    if !view.addresses.is_empty() {
        out.push_str(&format!(
            "Fallback addresses: {}\n",
            view.addresses.join(", ")
        ));
    }
    let link = match (view.daemon_running, view.connected) {
        (false, _) => "daemon not running (senate setup service status)",
        (true, Some(true)) => "connected",
        (true, Some(false)) => "not connected (reconnecting)",
        (true, None) => "daemon not in node mode yet (restart senated)",
    };
    out.push_str(&format!("Control plane: {link}\n"));
    if let Some(machines) = &view.machines {
        for machine in &machines.machines {
            let state = if machine.online { "online" } else { "offline" };
            out.push_str(&format!(
                "  {:<20} {:<8} {} session(s)\n",
                machine.name, state, machine.session_count
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_says_whether_the_node_is_connected() {
        let mut view = NodeView {
            node_mode: true,
            hub: Some("studio".into()),
            addresses: vec!["studio.mesh:7443".into()],
            machine: "laptop".into(),
            daemon_running: true,
            connected: Some(true),
            machines: None,
        };
        let text = render(&view);
        assert!(text.contains("control plane studio"));
        assert!(text.contains("Control plane: connected"));
        assert!(text.contains("studio.mesh:7443"));
        view.connected = Some(false);
        assert!(render(&view).contains("reconnecting"));
        view.daemon_running = false;
        assert!(render(&view).contains("not running"));
        view.hub = None;
        assert!(render(&view).contains("Node mode: off"));
        assert!(render(&view).lines().all(|line| line.chars().count() <= 80));
    }
}
