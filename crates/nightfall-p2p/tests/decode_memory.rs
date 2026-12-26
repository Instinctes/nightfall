//! Reading a message must not take many times the memory it is made of.
//!
//! In a test binary of its own, because it counts every allocation.

use nightfall_consensus::{Block, Chain};
use nightfall_p2p::{decode_wire_text, PeerMsg};
use nightfall_types::{NetworkId, MAX_MESSAGE_BYTES};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ONE_TEST_AT_A_TIME: Mutex<()> = Mutex::new(());

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
        PEAK.fetch_max(live, Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(p, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Most memory in use at any time while `text` is read, in MiB.
fn peak(text: &str) -> usize {
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let _ = decode_wire_text(text);
    (PEAK.load(Relaxed) - before) >> 20
}

fn block() -> Block {
    let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
    let who = nightfall_crypto::WalletKeys::generate().address();
    chain.mine_block(&who, vec![], 1_800_000_000).unwrap()
}

/// `start`, then as many `items` as one frame holds, then `end`.
fn filled(start: &str, item: &str, end: &str) -> String {
    let count = (MAX_MESSAGE_BYTES - start.len() - end.len()) / item.len();
    format!("{start}{}{end}", item.repeat(count))
}

#[test]
fn a_full_frame_takes_a_few_times_its_size() {
    let _alone = ONE_TEST_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut fat = block();
    fat.body.outputs[0].payload = vec![7, 7, 7];
    let plain = serde_json::to_string(&PeerMsg::Blocks {
        blocks: vec![fat.clone()],
    })
    .unwrap();
    let (start, end) = plain.split_once("[7,7,7]").unwrap();
    let frames = [
        (
            "numbers",
            filled(&format!("{start}[7"), ",7", &format!("]{end}")),
        ),
        (
            "hex",
            filled(&format!("{start}\"hex:"), "77", &format!("\"{end}")),
        ),
        (
            "addresses",
            filled(r#"{"type":"peers","addrs":["""#, r#","""#, "]}"),
        ),
        (
            "a field nobody knows",
            filled(r#"{"type":"get_status","x":[0"#, ",0", "]}"),
        ),
        (
            "the same with blocks",
            filled(r#"{"type":"blocks","blocks":[],"x":[0"#, ",0", "]}"),
        ),
    ];
    for (what, frame) in frames {
        assert!(frame.len() <= MAX_MESSAGE_BYTES);
        let used = peak(&frame);
        assert!(used <= 24, "{what}: {used} MiB for a frame of 4 MiB");
    }
}

#[test]
fn every_kind_of_message_reads_as_before() {
    let _alone = ONE_TEST_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let block = block();
    let tx = r#"{"version":1,"inputs":[],"outputs":[],"kernels":[]}"#;
    let messages = [
        PeerMsg::Hello {
            wire: 6,
            network: NetworkId::Devnet,
            genesis: "00".into(),
            height: 1,
            tip: "11".into(),
            agent: "nightfalld/2.0.3".into(),
            listen_port: 1,
            pruned: true,
            first_height: 9,
            compact: true,
        },
        PeerMsg::GetPeers,
        PeerMsg::Peers {
            addrs: vec!["1.2.3.4:5".into(), "6.7.8.9:0".into()],
        },
        PeerMsg::Ping { nonce: u64::MAX },
        PeerMsg::GetBlocks {
            from_height: 3,
            limit: 128,
        },
        PeerMsg::Blocks { blocks: vec![] },
        PeerMsg::Blocks {
            blocks: vec![block.clone(), block.clone()],
        },
        PeerMsg::Block { block },
        PeerMsg::Tx {
            tx: serde_json::from_str(tx).unwrap(),
        },
        PeerMsg::GetStatus,
        PeerMsg::Error {
            message: "no".into(),
        },
    ];
    for msg in messages {
        let value = serde_json::to_value(&msg).unwrap();
        let mut texts = vec![serde_json::to_string(&msg).unwrap(), value.to_string()];
        // Unknown fields are skipped, and the tag may come last.
        let mut fields = value.as_object().unwrap().clone();
        let kind = fields.remove("type").unwrap();
        let mut text = String::from(r#"{"later":{"a":[1,2]}"#);
        for (name, field) in &fields {
            text += &format!(",\"{name}\":{field}");
        }
        texts.push(format!("{text},\"type\":{kind}}}"));
        for text in texts {
            let read = decode_wire_text(&text).unwrap();
            assert_eq!(serde_json::to_value(read).unwrap(), value, "{text:.200}");
        }
    }
    for bad in [
        "",
        "{}",
        "[]",
        r#"{"type":"nonsense"}"#,
        r#"{"type":"blocks"}"#,
        r#"{"type":"blocks","blocks":{}}"#,
        r#"{"type":"tx","blocks":[]}"#,
        r#"{"type":"peers","addrs":[1]}"#,
        r#"{"type":"blocks","blocks":[]} x"#,
    ] {
        assert!(decode_wire_text(bad).is_err(), "{bad}");
        assert!(serde_json::from_str::<PeerMsg>(bad).is_err(), "{bad}");
    }
}
