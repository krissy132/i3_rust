//! EWMH `_NET_CLIENT_LIST` integration coverage.

mod common;

use std::time::Instant;

use common::{Client, Env, POLL_INTERVAL, SKIP_MSG, STARTUP_TIMEOUT};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, Window};

fn read_client_list(client: &Client) -> Vec<Window> {
    let atom = client
        .intern("_NET_CLIENT_LIST")
        .expect("the WM must publish _NET_CLIENT_LIST");
    let reply = client
        .conn()
        .get_property(false, client.root, atom, AtomEnum::WINDOW, 0, 65_536)
        .expect("must request _NET_CLIENT_LIST")
        .reply()
        .expect("must receive _NET_CLIENT_LIST");
    if reply.format != 32 {
        return Vec::new();
    }
    reply
        .value
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| u32::from_ne_bytes(*bytes))
        .collect()
}

fn wait_for_client_list(client: &Client, expected: Window, present: bool) -> Vec<Window> {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        let clients = read_client_list(client);
        if clients.contains(&expected) == present {
            return clients;
        }
        assert!(Instant::now() < deadline, "deadline exceeded");
        std::thread::sleep(POLL_INTERVAL);
    }
}

#[test]
fn client_list_contains_only_managed_windows() {
    let Some(env): Option<Env> = common::setup() else {
        println!("{SKIP_MSG}");
        return;
    };

    let managed = env.client.create_window("managed", false);
    env.client.map_window(managed);
    env.client.wait_tiled(managed);

    // An override-redirect window is a real root child but is not a client
    // managed by the WM, so it must not appear in _NET_CLIENT_LIST.
    let unmanaged = env.client.create_window("unmanaged", true);
    env.client.map_window(unmanaged);

    let clients = wait_for_client_list(&env.client, managed, true);
    assert!(
        clients.contains(&managed),
        "the managed window must be published"
    );
    assert!(
        !clients.contains(&unmanaged),
        "an unmanaged root child must not be published"
    );
}
