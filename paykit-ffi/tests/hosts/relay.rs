//! A sign-in relay on loopback, and the app that asks to join over it (Dispatch wire 3.10.1).

use crate::{
    relay::{RelayClient, Relays},
    HostRail, RuntimeTimer,
};
use paykit_sdk::Paykit;
use pubky_dispatch_client::{approval::ApprovalLink, store::MemoryStore};
use pubky_dispatch_core::{
    enc::{b64, pubky_id},
    records::AuthRequest,
};
use pubky_dispatch_harness::{parties::Asking, World};
use pubky_dispatch_signer::ApprovedRequest;
use std::{
    collections::HashMap,
    error::Error,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

/// The Pubky sign-in link of `auth` over `relay`, before an app request is attached to it.
pub(crate) fn sign_in_url(relay: &str, auth: &AuthRequest) -> String {
    format!(
        "pubkyauth://signin_grant?caps={}&relay={relay}&cid={}&cpk={}&secret={}",
        auth.caps,
        auth.client_id,
        pubky_id(&auth.client_key),
        b64(&auth.secret)
    )
}

/// A Pubky Auth relay inbox on loopback: it keeps one message for each channel.
pub(crate) struct Relay {
    url: String,
    messages: Mutex<HashMap<String, Vec<u8>>>,
    posts: AtomicUsize,
    /// Closes each connection without storing or answering.
    away: AtomicBool,
}

impl Relay {
    pub(crate) fn start() -> Result<Arc<Self>, Box<dyn Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let relay = Arc::new(Self {
            url: format!("http://{}/inbox/", listener.local_addr()?),
            messages: Mutex::default(),
            posts: AtomicUsize::new(0),
            away: AtomicBool::new(false),
        });
        let serving = relay.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                // A caller that gave up closes the connection.
                let _ = serving.serve(stream);
            }
        });
        Ok(relay)
    }

    fn serve(&self, mut stream: TcpStream) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let (mut line, mut length) = (String::new(), 0);
        reader.read_line(&mut line)?;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header)?;
            if header.trim().is_empty() {
                break;
            }
            if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        let mut words = line.split(' ');
        let (method, channel) = (words.next(), words.next().unwrap_or_default().to_owned());
        if method == Some("POST") {
            self.posts.fetch_add(1, Ordering::SeqCst);
        }
        if self.away.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut messages = self.messages.lock().unwrap();
        let (status, found) = match method {
            Some("POST") => {
                messages.insert(channel, body);
                (200, Vec::new())
            }
            Some("GET") => match messages.get(&channel) {
                Some(message) => (200, message.clone()),
                None => (408, Vec::new()),
            },
            _ => {
                messages.remove(&channel);
                (200, Vec::new())
            }
        };
        let head = format!(
            "HTTP/1.1 {status} answer\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            found.len()
        );
        stream.write_all(head.as_bytes())?;
        stream.write_all(&found)
    }

    #[cfg(test)]
    pub(crate) fn posts(&self) -> usize {
        self.posts.load(Ordering::SeqCst)
    }

    /// Whether it closes each connection without storing or answering from now on.
    #[cfg(test)]
    pub(crate) fn stay_away(&self, away: bool) {
        self.away.store(away, Ordering::SeqCst);
    }

    /// The sign-in link of `asking` over this relay.
    pub(crate) fn link(&self, asking: &Asking) -> Result<String, Box<dyn Error>> {
        let signed = serde_json::to_vec(asking.request.signed())?;
        let url = sign_in_url(&self.url, &asking.auth);
        Ok(ApprovalLink::attach(&url, &signed, None).map_err(|_| "the link doesn't build")?)
    }

    /// The app reads its approval from the relay and joins the identity with it.
    pub(crate) async fn joins(
        &self,
        world: &World,
        asking: &Asking,
        identity: [u8; 32],
        rail: Arc<HostRail>,
    ) -> Result<(), Box<dyn Error>> {
        let link = ApprovalLink::parse(&self.link(asking)?).map_err(|_| "the link")?;
        let relay = RelayClient::new(Relays::Loopback)?;
        let read = link.inbox().read(&relay, Duration::from_secs(5)).await;
        let delivery = read.map_err(|_| "the relay")?.ok_or("no approval")?;
        let approved = ApprovedRequest {
            request: link.request().hash(),
            app_id: asking.keys.app_id_bytes(),
            caps: asking.auth.caps.clone(),
            claim: delivery.claim,
        };
        Box::pin(Paykit::join(
            world.app_env(Arc::new(MemoryStore::new())),
            Default::default(),
            asking.join_request(identity, &approved)?,
            rail,
            Arc::new(RuntimeTimer),
        ))
        .await?;
        Ok(())
    }
}
