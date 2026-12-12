//! The VST rack protocol, shared by both platforms' helper processes: the
//! Carla-based `data/vsthost.py` on Linux and `crossfade-vsthost.exe`
//! (`vsthost/`) on Windows speak the same JSON lines on stdin/stdout.
//! This module builds the commands and folds the replies into the runtime
//! state the effects dialog shows; spawning and wiring the helpers is the
//! platform's business (`fx.rs`, `audio/wasapi/fxhost.rs`).
//!
//! Live rack edits (`add`, `remove`, `reorder`) are optional: a helper
//! lists "edit" in the `caps` of its `ready` reply when it takes them.
//! Without it, any change to the plugin set means a new helper.

use crate::config::ChannelConfig;

/// One parameter of a loaded VST plugin, as reported by the helper.
#[derive(Clone, Debug)]
pub struct VstParamInfo {
    pub index: u32,
    pub name: String,
    pub min: f64,
    pub max: f64,
    pub value: f64,
    pub toggled: bool,
    pub integer: bool,
}

/// Shown on every row of a rack whose host crashed twice in a row with the
/// same plugins; any change to the set of enabled plugins starts a new host.
pub const RACK_CRASHING: &str =
    "The plugin host keeps crashing, so the rack is off. Turn a plugin off to find the one that crashes.";

#[derive(Clone, Debug)]
pub enum VstState {
    Loading,
    Loaded,
    Failed(String),
}

/// Processing latency a plugin reports.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Latency {
    pub frames: u32,
    pub sample_rate: f64,
}

impl Latency {
    pub fn millis(self) -> f64 {
        if self.sample_rate > 0.0 {
            f64::from(self.frames) * 1000.0 / self.sample_rate
        } else {
            0.0
        }
    }
}

/// Runtime info for one configured VST plugin (UI reads this to render
/// parameter rows).
#[derive(Clone, Debug)]
pub struct VstRuntime {
    pub cfg_id: u64,
    pub state: VstState,
    /// The plugin ships its own editor window (openable via show_vst_ui).
    pub has_ui: bool,
    pub params: Vec<VstParamInfo>,
    /// Reported processing latency (None until the host reports it, or
    /// when the host cannot).
    pub latency: Option<Latency>,
}

impl VstRuntime {
    pub fn loading(cfg_id: u64) -> Self {
        Self {
            cfg_id,
            state: VstState::Loading,
            has_ui: false,
            params: Vec::new(),
            latency: None,
        }
    }
}

/// What a helper protocol line amounted to.
#[derive(Default)]
pub struct VstReplyOutcome {
    /// Plugin load results (or latencies) arrived; the effects dialog
    /// should refresh.
    pub structure_changed: bool,
    /// Parameter edits made in a plugin's native UI: (cfg_id, index, value).
    /// The caller persists these into the channel config.
    pub params: Vec<(u64, u32, f64)>,
    /// Capabilities from the helper's `ready` reply.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub caps: Option<Vec<String>>,
}

/// One plugin as the VST host was told to load it.
#[derive(Clone, PartialEq)]
pub struct RackEntry {
    pub cfg_id: u64,
    /// Everything that requires a reload when it changes.
    pub sig: String,
    /// The `load`/`add` payload.
    pub json: serde_json::Value,
}

/// The channel's enabled plugins, as the host is told to load them.
pub fn entries(cfg: &ChannelConfig) -> Vec<RackEntry> {
    cfg.enabled_vsts()
        .iter()
        .map(|p| RackEntry {
            cfg_id: p.id,
            sig: format!(
                "{}\x1f{}\x1f{}\x1f{}",
                p.path,
                p.label,
                p.unique_id,
                p.format.as_str()
            ),
            json: serde_json::json!({
                "cfg_id": p.id,
                "path": p.path,
                "format": p.format.as_str(),
                "name": p.name,
                "label": p.label,
                "unique_id": p.unique_id,
                "active": true,
                "params": p.params,
            }),
        })
        .collect()
}

/// Same plugins (ids, binaries, classes) in the same order.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn same_rack(a: &[RackEntry], b: &[RackEntry]) -> bool {
    a.len() == b.len()
        && a
            .iter()
            .zip(b)
            .all(|(x, y)| x.cfg_id == y.cfg_id && x.sig == y.sig)
}

/// Signature of a plugin set: a helper started for a different signature
/// must be replaced (or edited live). Empty when no plugin is enabled.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn signature(entries: &[RackEntry]) -> String {
    entries
        .iter()
        .map(|e| format!("{}\x1f{}", e.cfg_id, e.sig))
        .collect::<Vec<_>>()
        .join("\x1e")
}

/// The `load` command for a plugin set.
pub fn load_command(entries: &[RackEntry]) -> String {
    let plugins: Vec<&serde_json::Value> = entries.iter().map(|e| &e.json).collect();
    serde_json::json!({ "cmd": "load", "plugins": plugins }).to_string()
}

/// Runtime entries in the Loading state for a plugin set.
pub fn loading_runtime(entries: &[RackEntry]) -> Vec<VstRuntime> {
    entries.iter().map(|e| VstRuntime::loading(e.cfg_id)).collect()
}

/// The protocol commands that turn a rack running `old` into `new`
/// without reloading the plugins both have in common.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn edit_commands(old: &[RackEntry], new: &[RackEntry]) -> Vec<serde_json::Value> {
    let mut cmds = Vec::new();
    let mut order: Vec<u64> = Vec::new();
    for o in old {
        if new.iter().any(|n| n.cfg_id == o.cfg_id && n.sig == o.sig) {
            order.push(o.cfg_id);
        } else {
            cmds.push(serde_json::json!({ "cmd": "remove", "cfg_id": o.cfg_id }));
        }
    }
    for n in new {
        if !order.contains(&n.cfg_id) {
            cmds.push(serde_json::json!({ "cmd": "add", "plugin": n.json }));
            order.push(n.cfg_id);
        }
    }
    let wanted: Vec<u64> = new.iter().map(|n| n.cfg_id).collect();
    if order != wanted {
        cmds.push(serde_json::json!({ "cmd": "reorder", "cfg_ids": wanted }));
    }
    cmds
}

pub fn set_command(cfg_id: u64, index: u32, value: f64) -> String {
    serde_json::json!({ "cmd": "set", "cfg_id": cfg_id, "param": index, "value": value })
        .to_string()
}

pub fn show_ui_command(cfg_id: u64, on: bool) -> String {
    serde_json::json!({ "cmd": "show_ui", "cfg_id": cfg_id, "on": on }).to_string()
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn quit_command() -> String {
    serde_json::json!({ "cmd": "quit" }).to_string()
}

/// Whether a protocol line is the helper's `ready` greeting.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn is_ready(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .is_ok_and(|v| v["reply"].as_str() == Some("ready"))
}

/// Mirror a value into the runtime cache so a dialog rebuild shows it.
pub fn mirror_param(runtime: &mut [VstRuntime], cfg_id: u64, index: u32, value: f64) {
    if let Some(rt) = runtime.iter_mut().find(|r| r.cfg_id == cfg_id)
        && let Some(p) = rt.params.iter_mut().find(|p| p.index == index)
    {
        p.value = value;
    }
}

/// Fold one protocol line from channel `id`'s helper into `runtime`.
pub fn handle_reply(id: u64, runtime: &mut [VstRuntime], line: &str) -> VstReplyOutcome {
    let mut outcome = VstReplyOutcome::default();
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
        return outcome;
    };
    match v["reply"].as_str() {
        Some("ready") => {
            outcome.caps = Some(
                v["caps"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c.as_str().map(str::to_string))
                    .collect(),
            );
        }
        Some("loaded") => {
            for item in v["plugins"].as_array().into_iter().flatten() {
                let Some(cfg_id) = item["cfg_id"].as_u64() else {
                    continue;
                };
                let Some(rt) = runtime.iter_mut().find(|r| r.cfg_id == cfg_id) else {
                    continue;
                };
                if item["ok"].as_bool() == Some(true) {
                    rt.state = VstState::Loaded;
                    rt.has_ui = item["has_ui"].as_bool().unwrap_or(false);
                    rt.params = item["params"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|p| {
                            Some(VstParamInfo {
                                index: u32::try_from(p["index"].as_u64()?).ok()?,
                                name: p["name"].as_str().unwrap_or("Parameter").to_string(),
                                min: p["min"].as_f64().unwrap_or(0.0),
                                max: p["max"].as_f64().unwrap_or(1.0),
                                value: p["value"].as_f64().unwrap_or(0.0),
                                toggled: p["toggled"].as_bool().unwrap_or(false),
                                integer: p["integer"].as_bool().unwrap_or(false),
                            })
                        })
                        .collect();
                } else {
                    rt.state = VstState::Failed(
                        item["error"]
                            .as_str()
                            .unwrap_or("Could not load the plugin")
                            .to_string(),
                    );
                }
            }
            outcome.structure_changed = true;
        }
        Some("latency") => {
            let sample_rate = v["sample_rate"].as_f64().unwrap_or(0.0);
            for item in v["plugins"].as_array().into_iter().flatten() {
                let (Some(cfg_id), Some(frames)) =
                    (item["cfg_id"].as_u64(), item["frames"].as_u64())
                else {
                    continue;
                };
                let latency = Some(Latency {
                    frames: u32::try_from(frames).unwrap_or(u32::MAX),
                    sample_rate,
                });
                if let Some(rt) = runtime.iter_mut().find(|r| r.cfg_id == cfg_id)
                    && rt.latency != latency
                {
                    rt.latency = latency;
                    outcome.structure_changed = true;
                }
            }
        }
        Some("param") => {
            // Edited in the plugin's native window; mirror + persist.
            if let (Some(cfg_id), Some(index), Some(value)) = (
                v["cfg_id"].as_u64(),
                v["param"].as_u64().and_then(|i| u32::try_from(i).ok()),
                v["value"].as_f64(),
            ) {
                mirror_param(runtime, cfg_id, index, value);
                outcome.params.push((cfg_id, index, value));
            }
        }
        Some("error" | "fatal") => {
            if let Some(e) = v["error"].as_str() {
                eprintln!("gleem-crossfade: VST host for channel {id}: {e}");
            }
        }
        _ => {}
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime() -> Vec<VstRuntime> {
        vec![VstRuntime::loading(1), VstRuntime::loading(2)]
    }

    #[test]
    fn loaded_reply_fills_runtime() {
        let mut rt = runtime();
        let line = r#"{"reply":"loaded","plugins":[
            {"cfg_id":1,"ok":true,"name":"Gate","has_ui":true,"params":[
                {"index":409613204,"name":"Output gain","min":0,"max":1000,"value":1,
                 "toggled":false,"integer":false}]},
            {"cfg_id":2,"ok":false,"error":"The plugin is no longer installed"}]}"#
            .replace('\n', "");
        let out = handle_reply(1, &mut rt, &line);
        assert!(out.structure_changed);
        assert!(matches!(rt[0].state, VstState::Loaded));
        assert!(rt[0].has_ui);
        assert_eq!(rt[0].params[0].index, 409_613_204);
        assert!(matches!(&rt[1].state, VstState::Failed(e) if e.contains("no longer")));
    }

    #[test]
    fn param_reply_is_mirrored_and_reported() {
        let mut rt = runtime();
        handle_reply(
            1,
            &mut rt,
            r#"{"reply":"loaded","plugins":[{"cfg_id":1,"ok":true,"params":[{"index":7,"value":0.5}]}]}"#,
        );
        let out =
            handle_reply(1, &mut rt, r#"{"reply":"param","cfg_id":1,"param":7,"value":0.25}"#);
        assert_eq!(out.params, vec![(1, 7, 0.25)]);
        assert_eq!(rt[0].params[0].value, 0.25);
    }

    #[test]
    fn ready_reports_caps_and_latency_updates_runtime() {
        let mut rt = runtime();
        let out = handle_reply(1, &mut rt, r#"{"reply":"ready","caps":["edit"]}"#);
        assert_eq!(out.caps, Some(vec!["edit".to_string()]));
        // A helper without caps (crossfade-vsthost.exe) reports none.
        let out = handle_reply(1, &mut rt, r#"{"reply":"ready"}"#);
        assert_eq!(out.caps, Some(Vec::new()));
        let out = handle_reply(
            1,
            &mut rt,
            r#"{"reply":"latency","sample_rate":48000,"plugins":[{"cfg_id":2,"frames":480}]}"#,
        );
        assert!(out.structure_changed);
        assert_eq!(rt[1].latency.map(Latency::millis), Some(10.0));
    }

    fn entry(cfg_id: u64, sig: &str) -> RackEntry {
        RackEntry {
            cfg_id,
            sig: sig.to_string(),
            json: serde_json::json!({ "cfg_id": cfg_id }),
        }
    }

    fn cmds(old: &[RackEntry], new: &[RackEntry]) -> Vec<String> {
        edit_commands(old, new)
            .iter()
            .map(|c| match c["cmd"].as_str().unwrap() {
                "remove" => format!("remove {}", c["cfg_id"]),
                "add" => format!("add {}", c["plugin"]["cfg_id"]),
                "reorder" => format!("reorder {}", c["cfg_ids"]),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
    }

    #[test]
    fn rack_edits_are_minimal() {
        let (a, b, c) = (entry(1, "a"), entry(2, "b"), entry(3, "c"));
        // Unchanged: nothing to send.
        assert!(cmds(&[a.clone(), b.clone()], &[a.clone(), b.clone()]).is_empty());
        // Removal keeps the rest in place.
        assert_eq!(cmds(&[a.clone(), b.clone(), c.clone()], &[a.clone(), c.clone()]), ["remove 2"]);
        // Additions append; no reorder when they belong at the end.
        assert_eq!(cmds(std::slice::from_ref(&a), &[a.clone(), b.clone()]), ["add 2"]);
        // An addition in front needs a reorder.
        assert_eq!(
            cmds(std::slice::from_ref(&a), &[b.clone(), a.clone()]),
            ["add 2", "reorder [2,1]"]
        );
        // Swapping two plugins reloads neither.
        assert_eq!(cmds(&[a.clone(), b.clone()], &[b.clone(), a.clone()]), ["reorder [2,1]"]);
        // A changed binary/class for the same id is a reload.
        let a2 = entry(1, "a2");
        assert_eq!(cmds(&[a.clone(), b.clone()], &[a2, b.clone()]), [
            "remove 1",
            "add 1",
            "reorder [1,2]"
        ]);
    }

    #[test]
    fn signature_tracks_ids_classes_and_order() {
        let (a, b) = (entry(1, "a"), entry(2, "b"));
        assert_eq!(signature(&[]), "");
        assert_ne!(signature(&[a.clone(), b.clone()]), signature(&[b.clone(), a.clone()]));
        assert_ne!(signature(std::slice::from_ref(&a)), signature(&[entry(1, "a2")]));
        assert_ne!(signature(std::slice::from_ref(&a)), signature(&[entry(3, "a")]));
    }

    #[test]
    fn latency_in_milliseconds() {
        let l = Latency { frames: 480, sample_rate: 48000.0 };
        assert!((l.millis() - 10.0).abs() < 1e-9);
        assert_eq!(Latency { frames: 480, sample_rate: 0.0 }.millis(), 0.0);
    }
}
