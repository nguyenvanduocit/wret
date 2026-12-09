//! WebSocket and EventSource (server-sent events) streams: what capture records
//! of them, and the page script that replays them.
//!
//! CDP `Fetch` sees neither a WebSocket's frames nor an event stream as it
//! arrives, so capture records them from `Network` events ([`StreamLog`]) and
//! replay swaps the page's `WebSocket` and `EventSource` for stand-ins that play
//! the recording back ([`replay_js`]): one mechanism for verify and `serve`.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

/// One recorded connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum Stream {
    WebSocket { url: String, frames: Vec<Frame> },
    EventSource { url: String, events: Vec<Event> },
}

/// One WebSocket message, in the order the page saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Frame {
    /// `true`: the page sent it; `false`: the server did.
    pub sent: bool,
    /// Binary message: `data` is base64.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub binary: bool,
    pub data: String,
}

/// One server-sent event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// Event type (`message` unless the server named one).
    pub event: String,
    /// Last event id (`id:` field), empty when none was sent.
    pub id: String,
    pub data: String,
}

/// Streams being recorded, filled from CDP `Network` events keyed by request id.
#[derive(Debug, Default)]
pub struct StreamLog {
    /// In the order the connections opened.
    open: Vec<Recorded>,
    by_id: HashMap<String, usize>,
}

#[derive(Debug)]
struct Recorded {
    websocket: bool,
    url: String,
    /// CDP timestamp of each message: sent and received frames reach wret on
    /// separate channels, the timestamps restore their order.
    frames: Vec<(f64, Frame)>,
    events: Vec<(f64, Event)>,
}

impl StreamLog {
    pub fn websocket_opened(&mut self, request_id: &str, url: &str) {
        self.open(request_id, url, true);
    }

    pub fn event_source_opened(&mut self, request_id: &str, url: &str) {
        self.open(request_id, url, false);
    }

    fn open(&mut self, request_id: &str, url: &str, websocket: bool) {
        self.by_id.insert(request_id.to_string(), self.open.len());
        self.open.push(Recorded {
            websocket,
            url: url.to_string(),
            frames: Vec::new(),
            events: Vec::new(),
        });
    }

    /// A WebSocket message. CDP opcode 1 is text, 2 binary (payload base64);
    /// control frames carry no page data and are left out.
    pub fn frame(&mut self, request_id: &str, at: f64, sent: bool, opcode: f64, payload: &str) {
        let binary = match opcode as u8 {
            1 => false,
            2 => true,
            _ => return,
        };
        if let Some(r) = self.get(request_id) {
            let data = payload.to_string();
            r.frames.push((at, Frame { sent, binary, data }));
        }
    }

    pub fn event(&mut self, request_id: &str, at: f64, event: Event) {
        if let Some(r) = self.get(request_id) {
            r.events.push((at, event));
        }
    }

    fn get(&mut self, request_id: &str) -> Option<&mut Recorded> {
        let &i = self.by_id.get(request_id)?;
        self.open.get_mut(i)
    }

    /// Every connection so far, in opening order, messages in time order. Of
    /// equal recordings (a page reloaded during capture) only the first is kept.
    pub fn streams(&self) -> Vec<Stream> {
        let mut out: Vec<Stream> = Vec::new();
        for r in &self.open {
            let stream = if r.websocket {
                Stream::WebSocket {
                    url: r.url.clone(),
                    frames: in_time_order(&r.frames),
                }
            } else {
                Stream::EventSource {
                    url: r.url.clone(),
                    events: in_time_order(&r.events),
                }
            };
            if !out.contains(&stream) {
                out.push(stream);
            }
        }
        out
    }
}

fn in_time_order<T: Clone>(timed: &[(f64, T)]) -> Vec<T> {
    let mut v = timed.to_vec();
    v.sort_by(|a, b| a.0.total_cmp(&b.0)); // stable: equal times keep arrival order
    v.into_iter().map(|(_, m)| m).collect()
}

/// What the replay script does with a connection to a URL that was not recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnMiss {
    /// Fail the connection and call the `__wretStreamMiss` binding (verify:
    /// a real connection would reach the network, CDP `Fetch` cannot stop a WebSocket).
    Report,
    /// Open a real connection (`serve`: it goes through the proxy, which logs it as MISS).
    Native,
}

/// Name of the CDP binding the replay script reports misses to ([`OnMiss::Report`]),
/// called with `{"kind": "WebSocket" | "EventSource", "url": ...}`.
pub const MISS_BINDING: &str = "__wretStreamMiss";

/// Runs before any page script and replaces `WebSocket` and `EventSource` with
/// stand-ins that play `streams` back: the n-th connection a document opens to a
/// URL gets the n-th recording of that URL (the last one once they run out). A
/// WebSocket delivers each server message once the page has sent as many messages
/// as it had before that one in the recording; an event stream delivers all its
/// events. Both then stay open, as the live connection did.
pub fn replay_js(streams: &[Stream], on_miss: OnMiss) -> String {
    let mut ws: BTreeMap<&str, Vec<&[Frame]>> = BTreeMap::new();
    let mut sse: BTreeMap<&str, Vec<&[Event]>> = BTreeMap::new();
    for s in streams {
        match s {
            Stream::WebSocket { url, frames } => ws.entry(url).or_default().push(frames),
            Stream::EventSource { url, events } => sse.entry(url).or_default().push(events),
        }
    }
    let table = serde_json::json!({ "ws": ws, "sse": sse });
    // `</script>` in a message must not end the <script> that `serve` inserts.
    let table = table.to_string().replace('<', "\\u003c");
    let native = on_miss == OnMiss::Native;
    format!(
        "(() => {{ const STREAMS = {table}; const NATIVE = {native}; const MISS = '{MISS_BINDING}'; {STREAM_REPLAY_JS} }})()"
    )
}

const STREAM_REPLAY_JS: &str = r#"
  const NativeWebSocket = globalThis.WebSocket;
  const NativeEventSource = globalThis.EventSource;
  const used = { ws: new Map(), sse: new Map() };
  const take = (kind, url) => {
    const list = STREAMS[kind][url];
    if (!list) return null;
    const n = used[kind].get(url) ?? 0;
    used[kind].set(url, n + 1);
    return list[Math.min(n, list.length - 1)];
  };
  const miss = (kind, url) => {
    try { globalThis[MISS](JSON.stringify({ kind, url })); } catch (_) {}
  };
  const later = (f) => setTimeout(f, 0);
  const fire = (target, ev) => {
    target.dispatchEvent(ev);
    const handler = target['on' + ev.type];
    if (typeof handler === 'function') handler.call(target, ev);
  };
  const define = (name, value) =>
    Object.defineProperty(globalThis, name, { value, writable: true, configurable: true });
  const constants = (cls, names) => names.forEach((n, i) => {
    Object.defineProperty(cls, n, { value: i });
    Object.defineProperty(cls.prototype, n, { value: i });
  });

  if (NativeWebSocket) {
    const bytes = (b64, type) => {
      const raw = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
      return type === 'arraybuffer' ? raw.buffer : new Blob([raw]);
    };
    class WebSocket extends EventTarget {
      #frames; #at = 0; #sent = 0; #passed = 0; #origin;
      constructor(url, protocols) {
        let href;
        try {
          const u = new URL(url, location.href);
          if (u.protocol === 'http:') u.protocol = 'ws:';
          if (u.protocol === 'https:') u.protocol = 'wss:';
          u.hash = '';
          href = u.href;
        } catch (_) {
          return new NativeWebSocket(url, protocols); // throws the browser's own error
        }
        const frames = take('ws', href);
        if (!frames && NATIVE) return new NativeWebSocket(url, protocols);
        super();
        Object.assign(this, { url: href, readyState: 0, protocol: '', extensions: '',
          bufferedAmount: 0, binaryType: 'blob', onopen: null, onmessage: null,
          onerror: null, onclose: null });
        if (!frames) {
          miss('WebSocket', href);
          later(() => {
            this.readyState = 3;
            fire(this, new Event('error'));
            fire(this, new CloseEvent('close', { code: 1006, wasClean: false }));
          });
          return;
        }
        this.#frames = frames;
        this.#origin = new URL(href).origin;
        later(() => {
          if (this.readyState !== 0) return;
          this.readyState = 1;
          fire(this, new Event('open'));
          this.#pump();
        });
      }
      #pump() {
        while (this.readyState === 1 && this.#at < this.#frames.length) {
          const f = this.#frames[this.#at];
          if (f.sent) {
            if (this.#passed >= this.#sent) return;
            this.#passed++;
          } else {
            const data = f.binary ? bytes(f.data, this.binaryType) : f.data;
            later(() => {
              if (this.readyState === 1) fire(this, new MessageEvent('message', { data, origin: this.#origin }));
            });
          }
          this.#at++;
        }
      }
      send(_data) {
        if (this.readyState === 0) throw new DOMException('Still in CONNECTING state.', 'InvalidStateError');
        if (this.readyState !== 1) return;
        this.#sent++;
        this.#pump();
      }
      close(code, reason) {
        if (this.readyState >= 2) return;
        this.readyState = 2;
        later(() => {
          this.readyState = 3;
          fire(this, new CloseEvent('close', { code: code ?? 1005, reason: reason ?? '', wasClean: true }));
        });
      }
    }
    constants(WebSocket, ['CONNECTING', 'OPEN', 'CLOSING', 'CLOSED']);
    define('WebSocket', WebSocket);
  }

  if (NativeEventSource) {
    class EventSource extends EventTarget {
      constructor(url, init) {
        let href;
        try {
          const u = new URL(url, document.baseURI);
          u.hash = '';
          href = u.href;
        } catch (_) {
          return new NativeEventSource(url, init);
        }
        const events = take('sse', href);
        if (!events && NATIVE) return new NativeEventSource(url, init);
        super();
        Object.assign(this, { url: href, withCredentials: !!(init && init.withCredentials),
          readyState: 0, onopen: null, onmessage: null, onerror: null });
        if (!events) {
          miss('EventSource', href);
          later(() => {
            this.readyState = 2;
            fire(this, new Event('error'));
          });
          return;
        }
        const origin = new URL(href).origin;
        later(() => {
          if (this.readyState !== 0) return;
          this.readyState = 1;
          fire(this, new Event('open'));
          for (const e of events) {
            later(() => {
              if (this.readyState === 1) {
                fire(this, new MessageEvent(e.event, { data: e.data, lastEventId: e.id, origin }));
              }
            });
          }
        });
      }
      close() { this.readyState = 2; }
    }
    constants(EventSource, ['CONNECTING', 'OPEN', 'CLOSED']);
    define('EventSource', EventSource);
  }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_come_out_in_time_order_and_reloads_are_kept_once() {
        let mut log = StreamLog::default();
        log.websocket_opened("1", "ws://h/ws");
        // The reply's channel was drained before the sent frame's.
        log.frame("1", 2.0, false, 1.0, "echo:ping");
        log.frame("1", 1.0, true, 1.0, "ping");
        log.frame("1", 1.5, false, 9.0, ""); // ping control frame
        log.frame("unknown", 3.0, false, 1.0, "lost");
        log.websocket_opened("2", "ws://h/ws"); // the page reloaded
        log.frame("2", 4.0, true, 1.0, "ping");
        log.frame("2", 5.0, false, 1.0, "echo:ping");
        log.event_source_opened("3", "http://h/events");
        let event = Event {
            event: "message".into(),
            id: String::new(),
            data: "tick".into(),
        };
        log.event("3", 6.0, event.clone());
        let frame = |sent, data: &str| Frame {
            sent,
            binary: false,
            data: data.into(),
        };
        assert_eq!(
            log.streams(),
            [
                Stream::WebSocket {
                    url: "ws://h/ws".into(),
                    frames: vec![frame(true, "ping"), frame(false, "echo:ping")],
                },
                Stream::EventSource {
                    url: "http://h/events".into(),
                    events: vec![event],
                },
            ]
        );
    }

    #[test]
    fn replay_script_cannot_close_the_script_tag_it_sits_in() {
        let streams = [Stream::WebSocket {
            url: "ws://h/ws".into(),
            frames: vec![Frame {
                sent: false,
                binary: false,
                data: "</script><b>".into(),
            }],
        }];
        let js = replay_js(&streams, OnMiss::Native);
        assert!(!js.contains("</script>"), "{js}");
        assert!(js.contains("const NATIVE = true;"));
        assert!(js.contains(r#""\u003c/script>\u003cb>""#), "{js}");
    }
}
