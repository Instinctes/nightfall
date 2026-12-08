use nightfall_crypto::Address;
use nightfall_node::{NodeConfig, NodeHandle};
use nightfall_types::NetworkId;
use std::io;
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();

    anyhow::ensure!(
        args.len() == 5,
        "usage: devnet_manual_miner DATADIR P2P_PORT RPC_PORT ADDRESS"
    );

    let p2p: u16 = args[2].parse()?;
    let rpc: u16 = args[3].parse()?;

    let miner = Address::decode(&args[4]).map_err(|error| anyhow::anyhow!("{error}"))?;

    let node = NodeHandle::start(NodeConfig {
        network: NetworkId::Devnet,
        datadir: PathBuf::from(&args[1]),
        p2p_listen: format!("127.0.0.1:{p2p}"),
        rpc_listen: format!("127.0.0.1:{rpc}"),
        connect: Vec::new(),
        mine: false,
        miner: Some(miner),
        proxy: Some("off".to_owned()),
        mobile_listen: None,
        peers_url: Some("off".to_owned()),
        introducer: false,
        prune: false,
    })?;

    // The test drives production mine_one RPC explicitly.
    // Background mining must stay disabled.
    let mut line = String::new();
    let result = io::stdin().read_line(&mut line);

    node.shutdown()?;
    result?;

    Ok(())
}
