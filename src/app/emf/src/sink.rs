// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Where records go: the CloudWatch agent (TCP or UDP), stdout (Lambda and local), or memory
//! (tests).

use std::{
    collections::VecDeque,
    io::Write,
    net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket},
    sync::{Arc, Condvar, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::{Error, MetricsContext, serialize};

/// Takes a flushed context. `accept` never blocks on the network.
pub trait Sink: Send + Sync {
    fn accept(&self, ctx: &MetricsContext);
    /// Delivers what is still queued, waiting at most `deadline`. What can't be delivered by then
    /// is written to stderr (still as EMF), so it reaches the platform's log.
    fn shutdown(&self, deadline: Duration);
}

fn records(ctx: &MetricsContext, metric_extraction: bool) -> Vec<String> {
    serialize(ctx, metric_extraction).unwrap_or_else(|e| {
        // A context the logger let through always serializes; report rather than lose it silently.
        let mut report = MetricsContext::new(crate::config::DEFAULT_NAMESPACE, crate::DimensionSet::new());
        let _ = report.put_property("Level", "ERROR");
        let _ = report.put_property("Message", format!("EMF record not serialized: {e}"));
        serialize(&report, metric_extraction).unwrap_or_default()
    })
}

/// One record per line on stdout: what Lambda's log capture and a container's log driver read.
pub struct StdoutSink {
    metric_extraction: bool,
}

impl StdoutSink {
    pub fn new(metric_extraction: bool) -> Self {
        Self { metric_extraction }
    }
}

impl Sink for StdoutSink {
    fn accept(&self, ctx: &MetricsContext) {
        let mut out = std::io::stdout().lock();
        for record in records(ctx, self.metric_extraction) {
            let _ = writeln!(out, "{record}");
        }
        let _ = out.flush();
    }

    fn shutdown(&self, _deadline: Duration) {}
}

/// Keeps every record it is given, parsed: for tests.
#[derive(Default, Clone)]
pub struct MemorySink {
    records: Arc<Mutex<Vec<Value>>>,
}

impl MemorySink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn records(&self) -> Vec<Value> {
        self.records.lock().unwrap().clone()
    }

    pub fn clear(&self) {
        self.records.lock().unwrap().clear();
    }
}

impl Sink for MemorySink {
    fn accept(&self, ctx: &MetricsContext) {
        let mut stored = self.records.lock().unwrap();
        stored.extend(records(ctx, true).iter().map(|r| serde_json::from_str(r).unwrap()));
    }

    fn shutdown(&self, _deadline: Duration) {}
}

/// The agent's EMF listener: `tcp://host:port` or `udp://host:port`.
#[derive(Debug, Clone, PartialEq)]
pub enum Endpoint {
    Tcp(String, u16),
    Udp(String, u16),
}

impl Endpoint {
    /// The agent's default: TCP on the local host, port 25888 (the .NET library's default).
    pub fn default_tcp() -> Self {
        Endpoint::Tcp("127.0.0.1".into(), 25888)
    }

    pub fn parse(s: &str) -> Result<Self, Error> {
        let err = |why| Error::Endpoint(s.to_string(), why);
        let (scheme, rest) = s.split_once("://").ok_or_else(|| err("expected tcp://host:port or udp://host:port"))?;
        let (host, port) = rest.trim_end_matches('/').rsplit_once(':').ok_or_else(|| err("no port"))?;
        let port: u16 = port.parse().map_err(|_| err("the port isn't a number"))?;
        let host = host.trim_start_matches('[').trim_end_matches(']').to_string();
        if host.is_empty() {
            return Err(err("no host"));
        }
        match scheme {
            "tcp" => Ok(Endpoint::Tcp(host, port)),
            "udp" => Ok(Endpoint::Udp(host, port)),
            _ => Err(err("the scheme must be tcp or udp")),
        }
    }
}

struct Queue {
    lines: VecDeque<String>,
    closing: bool,
    abandon: bool,
    dropped: u64,
}

struct Shared {
    queue: Mutex<Queue>,
    changed: Condvar,
}

/// Sends records to the CloudWatch agent from a background thread. `accept` only queues (at most
/// `capacity` lines; past that, new lines are counted and dropped, as the .NET library drops
/// them); the thread connects with a timeout, reconnects with backoff (100 ms doubling to 5 s),
/// and keeps a line until it is written.
pub struct AgentSink {
    shared: Arc<Shared>,
    capacity: usize,
    metric_extraction: bool,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// Where undeliverable records go (stderr).
    fallback: Mutex<Box<dyn Write + Send>>,
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(5);

impl AgentSink {
    pub fn new(endpoint: Endpoint, capacity: usize, metric_extraction: bool) -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue { lines: VecDeque::new(), closing: false, abandon: false, dropped: 0 }),
            changed: Condvar::new(),
        });
        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("emf-agent-sink".into())
            .spawn(move || send_loop(endpoint, thread_shared))
            .expect("spawning the EMF sender thread");
        Self { shared, capacity, metric_extraction, thread: Mutex::new(Some(thread)), fallback: Mutex::new(Box::new(std::io::stderr())) }
    }

    /// Undeliverable records go to `writer` instead of stderr.
    pub fn with_fallback(self, writer: impl Write + Send + 'static) -> Self {
        *self.fallback.lock().unwrap() = Box::new(writer);
        self
    }

    fn write_fallback(&self, lines: &[String]) {
        let mut out = self.fallback.lock().unwrap();
        for line in lines {
            let _ = writeln!(out, "{line}");
        }
        let _ = out.flush();
    }

    /// Lines queued and not yet written.
    pub fn pending(&self) -> usize {
        self.shared.queue.lock().unwrap().lines.len()
    }
}

impl Sink for AgentSink {
    fn accept(&self, ctx: &MetricsContext) {
        let lines = records(ctx, self.metric_extraction);
        let mut queue = self.shared.queue.lock().unwrap();
        if queue.closing {
            // After shutdown: straight to stderr.
            drop(queue);
            self.write_fallback(&lines);
            return;
        }
        for line in lines {
            if queue.lines.len() < self.capacity {
                queue.lines.push_back(line);
            } else {
                queue.dropped += 1;
            }
        }
        self.shared.changed.notify_all();
    }

    fn shutdown(&self, deadline: Duration) {
        let until = Instant::now() + deadline;
        let mut queue = self.shared.queue.lock().unwrap();
        queue.closing = true;
        self.shared.changed.notify_all();
        while !queue.lines.is_empty() {
            let now = Instant::now();
            if now >= until {
                break;
            }
            queue = self.shared.changed.wait_timeout(queue, until - now).unwrap().0;
        }
        queue.abandon = true;
        let left: Vec<String> = queue.lines.drain(..).collect();
        let dropped = queue.dropped;
        self.shared.changed.notify_all();
        drop(queue);
        self.write_fallback(&left);
        if dropped > 0 {
            let mut ctx = MetricsContext::new(crate::config::DEFAULT_NAMESPACE, crate::DimensionSet::new());
            let _ = ctx.put_property("Level", "ERROR");
            let _ = ctx.put_property("Message", "EMF records dropped: the agent sink's queue was full");
            let _ = ctx.put_metric("EmfRecordsDropped", dropped as f64, crate::Unit::Count, crate::StorageResolution::Standard);
            self.write_fallback(&records(&ctx, self.metric_extraction));
        }
        if let Some(thread) = self.thread.lock().unwrap().take() {
            let _ = thread.join();
        }
    }
}

enum Connection {
    Tcp(TcpStream),
    Udp(UdpSocket, SocketAddr),
}

fn connect(endpoint: &Endpoint) -> std::io::Result<Connection> {
    let resolve = |host: &str, port: u16| {
        (host, port).to_socket_addrs()?.next().ok_or_else(|| std::io::Error::other("the agent's host resolves to no address"))
    };
    match endpoint {
        Endpoint::Tcp(host, port) => {
            let stream = TcpStream::connect_timeout(&resolve(host, *port)?, CONNECT_TIMEOUT)?;
            stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
            Ok(Connection::Tcp(stream))
        }
        Endpoint::Udp(host, port) => {
            let addr = resolve(host, *port)?;
            let socket = UdpSocket::bind(if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" })?;
            Ok(Connection::Udp(socket, addr))
        }
    }
}

fn send(connection: &mut Connection, line: &str) -> std::io::Result<()> {
    let mut message = Vec::with_capacity(line.len() + 1);
    message.extend_from_slice(line.as_bytes());
    message.push(b'\n');
    match connection {
        Connection::Tcp(stream) => stream.write_all(&message),
        Connection::Udp(socket, addr) => socket.send_to(&message, *addr).map(|_| ()),
    }
}

fn send_loop(endpoint: Endpoint, shared: Arc<Shared>) {
    let mut connection: Option<Connection> = None;
    let mut backoff = Duration::from_millis(100);
    loop {
        let line = {
            let mut queue = shared.queue.lock().unwrap();
            while queue.lines.is_empty() && !queue.abandon && !queue.closing {
                queue = shared.changed.wait(queue).unwrap();
            }
            if queue.abandon || (queue.closing && queue.lines.is_empty()) {
                return;
            }
            queue.lines.front().cloned().unwrap()
        };
        let result = match connection.as_mut() {
            Some(c) => send(c, &line),
            None => connect(&endpoint).and_then(|mut c| {
                let r = send(&mut c, &line);
                connection = Some(c);
                r
            }),
        };
        match result {
            Ok(()) => {
                backoff = Duration::from_millis(100);
                let mut queue = shared.queue.lock().unwrap();
                queue.lines.pop_front();
                shared.changed.notify_all();
            }
            Err(_) => {
                connection = None;
                // Wait out the backoff, unless shutdown abandons the queue first.
                let queue = shared.queue.lock().unwrap();
                let _ = shared.changed.wait_timeout_while(queue, backoff, |q| !q.abandon);
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DimensionSet, StorageResolution, Unit};
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    fn context(n: f64) -> MetricsContext {
        let mut ctx = MetricsContext::new("ns", DimensionSet::new());
        ctx.put_metric("M", n, Unit::Count, StorageResolution::Standard).unwrap();
        ctx
    }

    #[test]
    fn endpoints() {
        assert_eq!(Endpoint::parse("tcp://cwagent:25888").unwrap(), Endpoint::Tcp("cwagent".into(), 25888));
        assert_eq!(Endpoint::parse("udp://127.0.0.1:25888").unwrap(), Endpoint::Udp("127.0.0.1".into(), 25888));
        assert_eq!(Endpoint::parse("tcp://[::1]:25888").unwrap(), Endpoint::Tcp("::1".into(), 25888));
        assert!(Endpoint::parse("http://h:1").is_err());
        assert!(Endpoint::parse("tcp://h").is_err());
        assert!(Endpoint::parse("tcp://:1").is_err());
    }

    #[test]
    fn delivers_over_tcp_in_order() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let reader = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            BufReader::new(socket)
                .lines()
                .take(3)
                .map(|l| serde_json::from_str::<Value>(&l.unwrap()).unwrap()["M"].as_f64().unwrap())
                .collect::<Vec<_>>()
        });
        let sink = AgentSink::new(Endpoint::Tcp("127.0.0.1".into(), port), 100, true);
        for n in 0..3 {
            sink.accept(&context(n as f64));
        }
        sink.shutdown(Duration::from_secs(5));
        assert_eq!(reader.join().unwrap(), vec![0.0, 1.0, 2.0]);
    }

    #[test]
    fn waits_for_an_agent_that_starts_late() {
        // Reserve a port, close it: nothing listens until the "agent" binds it again.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let sink = AgentSink::new(Endpoint::Tcp("127.0.0.1".into(), port), 100, true);
        sink.accept(&context(7.0));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(sink.pending(), 1);
        let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
        let reader = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            BufReader::new(socket).lines().next().unwrap().unwrap()
        });
        sink.shutdown(Duration::from_secs(10));
        assert!(reader.join().unwrap().contains("\"M\":7.0"));
    }

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);
    impl Write for Buffer {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Buffer {
        fn lines(&self) -> Vec<Value> {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
        }
    }

    #[test]
    fn shutdown_gives_up_at_its_deadline_and_writes_what_is_left_to_the_fallback() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let fallback = Buffer::default();
        let sink = AgentSink::new(Endpoint::Tcp("127.0.0.1".into(), port), 100, true).with_fallback(fallback.clone());
        sink.accept(&context(1.0));
        let started = Instant::now();
        sink.shutdown(Duration::from_millis(500));
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(500) && took < Duration::from_secs(3), "{took:?}");
        assert_eq!(sink.pending(), 0);
        let lines = fallback.lines();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["M"], 1.0);
        assert!(lines[0]["_aws"].is_object(), "the fallback is still EMF");
        // After shutdown, records go straight to the fallback.
        sink.accept(&context(2.0));
        assert_eq!(fallback.lines()[1]["M"], 2.0);
    }

    #[test]
    fn a_full_queue_drops_new_records_and_says_how_many_at_shutdown() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let fallback = Buffer::default();
        let sink = AgentSink::new(Endpoint::Tcp("127.0.0.1".into(), port), 2, true).with_fallback(fallback.clone());
        for n in 0..5 {
            sink.accept(&context(n as f64));
        }
        assert_eq!(sink.pending(), 2);
        assert_eq!(sink.shared.queue.lock().unwrap().dropped, 3);
        sink.shutdown(Duration::from_millis(100));
        let lines = fallback.lines();
        assert_eq!(lines.len(), 3, "the two queued records, then the report");
        assert_eq!(lines[2]["EmfRecordsDropped"], 3.0);
        assert_eq!(lines[2]["Level"], "ERROR");
    }
}
