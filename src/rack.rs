//! The VST rack protocol, shared by both platforms' helper processes: the
//! Carla-based `data/vsthost.py` on Linux and `crossfade-vsthost.exe`
//! (`vsthost/`) on Windows speak the same JSON lines on stdin/stdout.
//! This module builds the commands and folds the replies into the runtime
//! state the effects dialog shows; spawning and wiring the helpers is the
//! platform's business (`fx.rs`, `audio/wasapi/fxhost.rs`).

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

#[derive(Clone, Debug)]
pub enum VstState {
    Loading,
    Loaded,
    Failed(String),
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
}

/// What a helper protocol line amounted to.
#[derive(Default)]
pub struct VstReplyOutcome {
    /// Plugin load results arrived; the effects dialog should refresh.
    pub structure_changed: bool,
    /// Parameter edits made in a plugin's native UI: (cfg_id, index, value).
    /// The caller persists these into the channel config.
    pub params: Vec<(u64, u32, f64)>,
}

/// Signature of the channel's enabled plugin set: a helper started for a
/// different signature must be respawned. Empty when no plugin is enabled.
pub fn signature(cfg: &ChannelConfig) -> String {
    cfg.enabled_vsts()
        .iter()
        .map(|p| {
            format!(
                "{}\x1f{}\x1f{}\x1f{}\x1f{}",
                p.id,
                p.path,
                p.label,
                p.unique_id,
                p.format.as_str()
            )
        })
        .collect::<Vec<_>>()
        .join("\x1e")
}

/// The `load` command for the channel's enabled plugins, plus their runtime
/// entries in the Loading state.
pub fn load_command(cfg: &ChannelConfig) -> (String, Vec<VstRuntime>) {
    let enabled = cfg.enabled_vsts();
    let plugins: Vec<serde_json::Value> = enabled
        .iter()
        .map(|p| {
            serde_json::json!({
                "cfg_id": p.id,
                "path": p.path,
                "format": p.format.as_str(),
                "name": p.name,
                "label": p.label,
                "unique_id": p.unique_id,
                "active": true,
                "params": p.params,
            })
        })
        .collect();
    let msg = serde_json::json!({ "cmd": "load", "plugins": plugins });
    let runtime = enabled
        .iter()
        .map(|p| VstRuntime {
            cfg_id: p.id,
            state: VstState::Loading,
            has_ui: false,
            params: Vec::new(),
        })
        .collect();
    (msg.to_string(), runtime)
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

/// Fold one protocol line from a helper into `runtime`.
pub fn handle_reply(runtime: &mut [VstRuntime], line: &str) -> VstReplyOutcome {
    let mut outcome = VstReplyOutcome::default();
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
        return outcome;
    };
    match v["reply"].as_str() {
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
                            .unwrap_or("could not load plugin")
                            .to_string(),
                    );
                }
            }
            outcome.structure_changed = true;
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
                eprintln!("gleem-crossfade: VST host: {e}");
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
        vec![
            VstRuntime {
                cfg_id: 1,
                state: VstState::Loading,
                has_ui: false,
                params: Vec::new(),
            },
            VstRuntime {
                cfg_id: 2,
                state: VstState::Loading,
                has_ui: false,
                params: Vec::new(),
            },
        ]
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
        let out = handle_reply(&mut rt, &line);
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
            &mut rt,
            r#"{"reply":"loaded","plugins":[{"cfg_id":1,"ok":true,"params":[{"index":7,"value":0.5}]}]}"#,
        );
        let out = handle_reply(&mut rt, r#"{"reply":"param","cfg_id":1,"param":7,"value":0.25}"#);
        assert_eq!(out.params, vec![(1, 7, 0.25)]);
        assert_eq!(rt[0].params[0].value, 0.25);
    }
}
