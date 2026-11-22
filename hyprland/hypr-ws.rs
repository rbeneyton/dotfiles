#!{{trim (command_output "realpath ~")}}/.cargo/bin/rust-script
// usage: hypr-ws.rs go <1-9> [move]     workspace N on the focused monitor
//        hypr-ws.rs step <+1|-1> [move] prev/next, clamped to the monitor's set
//        hypr-ws.rs watch               daemon: binds each monitor's tag decade
//                                       (ids = monitor_id*10 + [1..9]) to its
//                                       runtime name, and on monitor removal
//                                       adopts its windows onto the remaining
//                                       tags (Ei -> Mi). no monitor name is
//                                       ever read from the config
//        hypr-ws.rs tasks               waybar tasklist: one line per hyprland
//                                       event, the focused tag's window titles
//        hypr-ws.rs min                 minimize: hide into special:min<tag>,
//                                       the tag being the origin to restore to
// use hyprland's IPC socket directly

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::OnceLock;

fn socket(name: &str) -> String {
    format!(
        "{}/hypr/{}/{name}",
        std::env::var("XDG_RUNTIME_DIR").unwrap(),
        std::env::var("HYPRLAND_INSTANCE_SIGNATURE").unwrap()
    )
}

// one connection per request, like hyprctl. the path is built once: the
// tasklist redraws on every event, and socket() reads the environment
fn request_into(msg: &str, reply: &mut String) {
    static PATH: OnceLock<String> = OnceLock::new();
    let mut s = UnixStream::connect(PATH.get_or_init(|| socket(".socket.sock"))).unwrap();
    s.write_all(msg.as_bytes()).unwrap();
    reply.clear();
    s.read_to_string(reply).unwrap();
}

fn request(msg: &str) -> String {
    let mut reply = String::new();
    request_into(msg, &mut reply);
    reply
}

// integer value of the first "key": occurrence in hyprland's json reply
fn field(json: &str, key: &str) -> i64 {
    let needle = format!("\"{key}\":");
    let rest = json[json.find(&needle).unwrap() + needle.len()..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '-')
        .unwrap();
    rest[..end].parse().unwrap()
}

// (name, id, active workspace id) per monitor
fn monitors() -> Vec<(String, i64, i64)> {
    let mut v: Vec<(String, i64, i64)> = Vec::new();
    for line in request("monitors").lines() {
        if let Some(rest) = line.strip_prefix("Monitor ") {
            let (name, rest) = rest.split_once(" (ID ").unwrap();
            let id = rest.split(')').next().unwrap().parse().unwrap();
            v.push((name.to_string(), id, 0));
        } else if let Some(rest) = line.trim_start().strip_prefix("active workspace: ") {
            v.last_mut().unwrap().2 = rest.split_whitespace().next().unwrap().parse().unwrap();
        }
    }
    v
}

// bind every monitor's tag decade to its runtime name; persistent:true
// materializes the full set so each waybar bar shows all nine tags
fn sync_decades() {
    let mons = monitors();
    let mut batch = String::new();
    for (name, id, _) in &mons {
        for tag in 1..=9 {
            batch += &format!(
                "keyword workspace {},monitor:{name},persistent:true;",
                id * 10 + tag
            );
        }
    }
    // relocate tag workspaces stranded on the wrong monitor (hyprland grabs a
    // free workspace for a freshly connected output before the rules above exist)
    for line in request("workspaces").lines() {
        if let Some(rest) = line.strip_prefix("workspace ID ") {
            let mut words = rest.split_whitespace();
            let id: i64 = words.next().unwrap().parse().unwrap();
            let on = words.nth(3).unwrap().trim_end_matches(':');
            if (1..=9).contains(&(id % 10)) {
                if let Some((owner, ..)) = mons.iter().find(|(_, mid, _)| *mid == id / 10) {
                    if owner != on {
                        batch += &format!("dispatch moveworkspacetomonitor {id} {owner};");
                    }
                }
            }
        }
    }
    // switch any monitor left on a foreign workspace (e.g. the auto-assigned
    // one) to its own first tag, then give focus back
    let focused = field(&request("j/activeworkspace"), "monitorID");
    let mut moved = false;
    for (_, id, active) in &mons {
        if !(1..=9).contains(&(active - id * 10)) {
            batch += &format!("dispatch workspace {};", id * 10 + 1);
            moved = true;
        }
    }
    if moved {
        if let Some((name, ..)) = mons.iter().find(|(_, id, _)| *id == focused) {
            batch += &format!("dispatch focusmonitor {name};");
        }
    }
    request(&format!("[[BATCH]]{batch}"));
}

// move every window on a workspace whose monitor is gone to tag id%10, then
// leave the active workspace if it is orphaned itself
fn adopt_orphans() {
    // workspace decades of the remaining monitors
    let valid: Vec<i64> = monitors().iter().map(|&(_, id, _)| id * 10).collect();
    let orphan = |id: i64| id > 10 && id % 10 != 0 && !valid.contains(&(id / 10 * 10));
    let mut batch = String::new();
    // drop persistence on the dead decade so its emptied tags disappear
    for line in request("workspaces").lines() {
        if let Some(rest) = line.strip_prefix("workspace ID ") {
            let id: i64 = rest.split_whitespace().next().unwrap().parse().unwrap();
            if orphan(id) {
                batch += &format!("keyword workspace {id},persistent:false;");
            }
        }
    }
    let mut addr = "";
    for line in request("clients").lines() {
        if let Some(rest) = line.strip_prefix("Window ") {
            addr = rest.split_whitespace().next().unwrap();
        } else if let Some(rest) = line.trim_start().strip_prefix("workspace: ") {
            let (id, name) = rest.split_once(" (").unwrap();
            match name
                .trim_end_matches(')')
                .strip_prefix("special:min")
                .and_then(|tag| tag.parse::<i64>().ok())
            {
                Some(tag) if orphan(tag) => {
                    batch += &format!(
                        "dispatch movetoworkspacesilent special:min{},address:0x{addr};",
                        tag % 10
                    );
                }
                None => {
                    let id: i64 = id.parse().unwrap();
                    if orphan(id) {
                        batch += &format!(
                            "dispatch movetoworkspacesilent {},address:0x{addr};",
                            id % 10
                        );
                    }
                }
                _ => {}
            }
        }
    }
    if !batch.is_empty() {
        request(&format!("[[BATCH]]{batch}"));
    }
    let active = field(&request("j/activeworkspace"), "id");
    if orphan(active) {
        request(&format!("dispatch workspace {}", active % 10));
    }
}

fn write_escaped(out: &mut impl Write, mut text: &str) {
    while let Some(i) = text.find(['&', '<']) {
        out.write_all(text[..i].as_bytes()).unwrap();
        let entity: &[u8] = if text.as_bytes()[i] == b'&' {
            b"&amp;"
        } else {
            b"&lt;"
        };
        out.write_all(entity).unwrap();
        text = &text[i + 1..];
    }
    out.write_all(text.as_bytes()).unwrap();
}

fn render_tasks(out: &mut impl Write, reply: &mut String) {
    const TITLE_MAX: usize = 24;
    request_into("activeworkspace", reply);
    let ws: i64 = reply["workspace ID ".len()..]
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    request_into("clients", reply);
    let (mut show, mut min, mut title, mut first) = (false, false, "", true);
    for line in reply.lines() {
        let line = line.trim_start();
        if line.starts_with("Window ") {
            (show, min, title) = (false, false, "");
        } else if let Some(rest) = line.strip_prefix("workspace: ") {
            let (id, name) = rest.split_once(" (").unwrap();
            min = name
                .trim_end_matches(')')
                .strip_prefix("special:min")
                .is_some_and(|tag| tag.parse() == Ok(ws));
            show = min || id.parse() == Ok(ws);
        } else if let Some(rest) = line.strip_prefix("title: ") {
            title = rest
                .char_indices()
                .nth(TITLE_MAX)
                .map_or(rest, |(end, _)| &rest[..end]);
        } else if let Some(rest) = line.strip_prefix("focusHistoryID: ") {
            if show {
                let (open, close): (&[u8], &[u8]) = if min {
                    (b"<i>", b"</i>")
                } else if rest == "0" {
                    (b"<b>", b"</b>")
                } else {
                    (b"", b"")
                };
                if !first {
                    out.write_all(b"   ").unwrap();
                }
                first = false;
                out.write_all(open).unwrap();
                write_escaped(out, title);
                out.write_all(close).unwrap();
            }
        }
    }
    out.write_all(b"\n").unwrap();
}

fn tasks() {
    let mut events = BufReader::new(UnixStream::connect(socket(".socket2.sock")).unwrap());
    let (mut out, mut reply) = (std::io::stdout().lock(), String::new());
    let mut event = String::new();
    render_tasks(&mut out, &mut reply);
    loop {
        event.clear();
        if events.read_line(&mut event).unwrap() == 0 {
            return;
        }
        render_tasks(&mut out, &mut reply);
    }
}

fn hyprlock_running() -> bool {
    std::process::Command::new("pgrep")
        .args(["-x", "hyprlock"])
        .stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

// the daemon is spawned once by hyprland and nothing restarts it: if it dies the
// session silently loses wallpaper and bar recovery until the next login. every
// helper here unwraps and hyprland's ipc is briefly unavailable while an output
// is torn down, so each event runs under catch_unwind and the event socket is
// reconnected instead of ending the loop. the missing socket means the
// compositor is gone, which is the one reason to stop.
fn watch() {
    let path = socket(".socket2.sock");
    // hyprlock was up when an output died: losing the only output makes hyprland
    // drop its connection, after which it either aborts or lingers disconnected
    // spinning a core, so it is replaced unconditionally once an output is back.
    // killing it cannot unlock (ext-session-lock keeps the session locked) and the
    // new one takes over thanks to misc:allow_session_lock_restore
    let mut relock = false;
    while std::fs::exists(&path).unwrap_or(false) {
        if let Ok(events) = UnixStream::connect(&path) {
            let _ = std::panic::catch_unwind(sync_decades);
            for line in BufReader::new(events).lines() {
                let Ok(line) = line else { break };
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if line.starts_with("monitoradded>>") {
                        // let hyprland finish assigning the new output a workspace
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        sync_decades();
                        if std::mem::take(&mut relock) {
                            let _ = std::process::Command::new("pkill")
                                .args(["-KILL", "-x", "hyprlock"])
                                .status();
                            std::thread::sleep(std::time::Duration::from_millis(200));
                            request("dispatch exec hyprlock");
                        }
                    } else if line.starts_with("monitorremoved>>") {
                        relock |= hyprlock_running();
                        // let hyprland finish reassigning the dead monitor's workspaces
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        adopt_orphans();
                        // waybar freezes and hyprpaper crashes when an output dies:
                        // restart them (spawned by hyprland so the daemon holds no
                        // child to reap)
                        for prog in ["waybar", "hyprpaper"] {
                            let _ = std::process::Command::new("pkill")
                                .args(["-x", prog])
                                .status();
                        }
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        request("[[BATCH]]dispatch exec waybar;dispatch exec hyprpaper");
                    }
                }));
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let target = match args[1].as_str() {
        "watch" => return watch(),
        "tasks" => return tasks(),
        "min" => {
            let ws = field(&request("j/activeworkspace"), "id");
            request(&format!("dispatch movetoworkspacesilent special:min{ws}"));
            return;
        }
        "go" => {
            field(&request("j/activeworkspace"), "monitorID") * 10 + args[2].parse::<i64>().unwrap()
        }
        "step" => {
            let id = field(&request("j/activeworkspace"), "id");
            let next = id + args[2].parse::<i64>().unwrap();
            let base = id / 10 * 10;
            if next < base + 1 || next > base + 9 {
                return;
            }
            next
        }
        cmd => panic!("unknown command {cmd}"),
    };
    let dispatcher = match args.get(3).map(String::as_str) {
        Some("move") => "movetoworkspace",
        _ => "workspace",
    };
    request(&format!("dispatch {dispatcher} {target}"));
}
