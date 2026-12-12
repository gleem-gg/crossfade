//! Session-bus control API: the `gg.gleem.Crossfade.Mixer1` interface at
//! `/gg/gleem/Crossfade/Mixer`, exported on the D-Bus connection the
//! GApplication already owns. External integrations — hotkey daemons,
//! stream-deck software, desktop widgets, plain scripts — drive the mixer
//! through it; every method funnels into the same `ControlAction` core the
//! MIDI dispatch uses. The parameterless `StateChanged` signal fires
//! (coalesced, ~50 ms) after any mixer change; clients re-query via
//! `GetVolumes`. `GetLevels` serves the latest meter peaks for clients that
//! draw their own level meters; it is meant to be polled.
//!
//! Mixes are addressed by key: "monitor", "stream" and "vod" for the
//! built-in mixes (as before mixes became user-defined), the decimal mix id
//! for every other mix. `ListMixes`, `GetVolumes` and `GetLevels` report
//! the keys.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use crate::audio::{LevelTarget, MixId};
use crate::config::{Assignment, Config};

use super::window::ControlAction;

/// Latest peak levels per meter (linear 0..1, one value per audio channel),
/// as last reported by the audio backend.
pub type LevelCache = Rc<RefCell<HashMap<LevelTarget, Vec<f64>>>>;

pub struct DbusDeps {
    pub config: Rc<RefCell<Config>>,
    pub perform: Rc<dyn Fn(ControlAction)>,
    pub levels: LevelCache,
}

const IFACE: &str = "gg.gleem.Crossfade.Mixer1";
const PATH: &str = "/gg/gleem/Crossfade/Mixer";

const INTROSPECTION_XML: &str = r#"
<node>
  <interface name="gg.gleem.Crossfade.Mixer1">
    <method name="ListChannels">
      <arg type="a(tss)" name="channels" direction="out"/>
    </method>
    <method name="ListMixes">
      <arg type="a(sss)" name="mixes" direction="out"/>
    </method>
    <method name="GetVolumes">
      <arg type="s" name="json" direction="out"/>
    </method>
    <method name="GetLevels">
      <arg type="s" name="json" direction="out"/>
    </method>
    <method name="SetChannelVolume">
      <arg type="t" name="id" direction="in"/>
      <arg type="s" name="mix" direction="in"/>
      <arg type="d" name="value" direction="in"/>
    </method>
    <method name="SetChannelMute">
      <arg type="t" name="id" direction="in"/>
      <arg type="s" name="mix" direction="in"/>
      <arg type="b" name="muted" direction="in"/>
    </method>
    <method name="ToggleChannelMute">
      <arg type="t" name="id" direction="in"/>
      <arg type="s" name="mix" direction="in"/>
      <arg type="b" name="muted" direction="out"/>
    </method>
    <method name="SetMasterVolume">
      <arg type="s" name="mix" direction="in"/>
      <arg type="d" name="value" direction="in"/>
    </method>
    <method name="SetMasterMute">
      <arg type="s" name="mix" direction="in"/>
      <arg type="b" name="muted" direction="in"/>
    </method>
    <method name="ToggleMasterMute">
      <arg type="s" name="mix" direction="in"/>
      <arg type="b" name="muted" direction="out"/>
    </method>
    <method name="ListMidiProfiles">
      <arg type="a(ts)" name="profiles" direction="out"/>
    </method>
    <method name="SelectMidiProfile">
      <arg type="t" name="id" direction="in"/>
    </method>
    <signal name="StateChanged"/>
  </interface>
</node>
"#;

/// Export the interface; returns the StateChanged emitter, or None when the
/// app is not on a session bus (or registration failed).
pub fn register(application: &adw::Application, deps: DbusDeps) -> Option<Rc<dyn Fn()>> {
    let connection = application.dbus_connection()?;
    let node = gio::DBusNodeInfo::for_xml(INTROSPECTION_XML).ok()?;
    let interface = node.lookup_interface(IFACE)?;
    let deps = Rc::new(deps);
    let registered = connection
        .register_object(PATH, &interface)
        .method_call(move |_conn, _sender, _path, _iface, method, params, invocation| {
            handle(&deps, method, params, invocation);
        })
        .build();
    if let Err(e) = registered {
        eprintln!("gleem-crossfade: could not register the D-Bus control interface: {e}");
        return None;
    }
    let connection = connection.clone();
    Some(Rc::new(move || {
        let _ = connection.emit_signal(None, PATH, IFACE, "StateChanged", None);
    }))
}

fn channel_muted(cfg: &Config, id: u64, mix: MixId) -> bool {
    cfg.channel(id).is_some_and(|c| c.send(mix).muted)
}

fn master_muted(cfg: &Config, mix: MixId) -> bool {
    cfg.mix(mix).is_some_and(|m| m.muted)
}

/// The D-Bus name of a channel's input kind.
fn kind_name(assignment: Option<&Assignment>) -> &'static str {
    match assignment {
        Some(Assignment::Source { .. }) => "source",
        Some(Assignment::App { .. }) => "app",
        Some(Assignment::CatchAll) => "catch_all",
        Some(Assignment::Virtual) => "virtual",
        None => "none",
    }
}

fn handle(
    deps: &Rc<DbusDeps>,
    method: &str,
    params: glib::Variant,
    invocation: gio::DBusMethodInvocation,
) {
    let invalid = |invocation: gio::DBusMethodInvocation, msg: &str| {
        invocation.return_error(gio::DBusError::InvalidArgs, msg);
    };
    let parse_mix = |key: &str| {
        MixId::from_key(key).filter(|id| deps.config.borrow().mix(*id).is_some())
    };
    match method {
        "ListChannels" => {
            let cfg = deps.config.borrow();
            let rows: Vec<(u64, String, String)> = cfg
                .channels
                .iter()
                .map(|c| {
                    let kind = kind_name(c.assignment.as_ref());
                    (c.id, c.name.clone(), kind.to_string())
                })
                .collect();
            invocation.return_value(Some(&(rows,).to_variant()));
        }
        "ListMixes" => {
            let cfg = deps.config.borrow();
            let rows: Vec<(String, String, String)> = cfg
                .mixes
                .iter()
                .map(|m| {
                    let kind = if m.is_output() { "output" } else { "virtual_mic" };
                    (m.id.key(), m.name.clone(), kind.to_string())
                })
                .collect();
            invocation.return_value(Some(&(rows,).to_variant()));
        }
        "GetVolumes" => {
            let cfg = deps.config.borrow();
            let mix_state = |volume: f64, muted: bool| {
                serde_json::json!({ "volume": volume, "muted": muted })
            };
            // Per-mix objects keyed by mix key: channel sends and master
            // levels keep the shape they had with the three fixed mixes.
            let json = serde_json::json!({
                "mixes": cfg.mixes.iter().map(|m| serde_json::json!({
                    "key": m.id.key(),
                    "name": m.name,
                    "color": m.color,
                    "kind": if m.is_output() { "output" } else { "virtual_mic" },
                })).collect::<Vec<_>>(),
                "channels": cfg.channels.iter().map(|c| {
                    let mut obj = serde_json::json!({
                        "id": c.id,
                        "name": c.name,
                        "color": c.color,
                        "kind": kind_name(c.assignment.as_ref()),
                        "linked": c.linked,
                    });
                    for m in &cfg.mixes {
                        let s = c.send(m.id);
                        obj[m.id.key()] = mix_state(s.volume, s.muted);
                    }
                    obj
                }).collect::<Vec<_>>(),
                "master": cfg.mixes.iter()
                    .map(|m| (m.id.key(), mix_state(m.volume, m.muted)))
                    .collect::<serde_json::Map<_, _>>(),
                "vod_mix_enabled": cfg.mix(MixId::VOD).is_some(),
                "active_midi_profile": cfg.midi.active_profile,
            });
            invocation.return_value(Some(&(json.to_string(),).to_variant()));
        }
        "GetLevels" => {
            let cfg = deps.config.borrow();
            let levels = deps.levels.borrow();
            let get = |target: LevelTarget| levels.get(&target).cloned().unwrap_or_default();
            let channels: serde_json::Map<String, serde_json::Value> = cfg
                .channels
                .iter()
                .map(|c| (c.id.to_string(), get(LevelTarget::Channel(c.id)).into()))
                .collect();
            // One key per mix, as in GetVolumes; "vod" stays present (empty)
            // without a VOD mix, as before mixes became user-defined.
            let mut json = serde_json::json!({ "channels": channels, "vod": [] });
            for m in &cfg.mixes {
                json[m.id.key()] = get(LevelTarget::Mix(m.id)).into();
            }
            invocation.return_value(Some(&(json.to_string(),).to_variant()));
        }
        "SetChannelVolume" => {
            let Some((id, mix, value)) = params.get::<(u64, String, f64)>() else {
                return invalid(invocation, "expected (t id, s mix, d value)");
            };
            let Some(mix) = parse_mix(&mix) else {
                return invalid(invocation, "unknown mix (see ListMixes)");
            };
            if deps.config.borrow().channel(id).is_none() {
                return invalid(invocation, "unknown channel id");
            }
            (deps.perform)(ControlAction::SetChannelVolume { id, mix, value });
            invocation.return_value(None);
        }
        "SetChannelMute" => {
            let Some((id, mix, muted)) = params.get::<(u64, String, bool)>() else {
                return invalid(invocation, "expected (t id, s mix, b muted)");
            };
            let Some(mix) = parse_mix(&mix) else {
                return invalid(invocation, "unknown mix (see ListMixes)");
            };
            if deps.config.borrow().channel(id).is_none() {
                return invalid(invocation, "unknown channel id");
            }
            (deps.perform)(ControlAction::SetChannelMute {
                id,
                mix,
                muted: Some(muted),
            });
            invocation.return_value(None);
        }
        "ToggleChannelMute" => {
            let Some((id, mix)) = params.get::<(u64, String)>() else {
                return invalid(invocation, "expected (t id, s mix)");
            };
            let Some(mix) = parse_mix(&mix) else {
                return invalid(invocation, "unknown mix (see ListMixes)");
            };
            if deps.config.borrow().channel(id).is_none() {
                return invalid(invocation, "unknown channel id");
            }
            (deps.perform)(ControlAction::SetChannelMute {
                id,
                mix,
                muted: None,
            });
            let muted = channel_muted(&deps.config.borrow(), id, mix);
            invocation.return_value(Some(&(muted,).to_variant()));
        }
        "SetMasterVolume" => {
            let Some((mix, value)) = params.get::<(String, f64)>() else {
                return invalid(invocation, "expected (s mix, d value)");
            };
            let Some(mix) = parse_mix(&mix) else {
                return invalid(invocation, "unknown mix (see ListMixes)");
            };
            (deps.perform)(ControlAction::SetMasterVolume { mix, value });
            invocation.return_value(None);
        }
        "SetMasterMute" => {
            let Some((mix, muted)) = params.get::<(String, bool)>() else {
                return invalid(invocation, "expected (s mix, b muted)");
            };
            let Some(mix) = parse_mix(&mix) else {
                return invalid(invocation, "unknown mix (see ListMixes)");
            };
            (deps.perform)(ControlAction::SetMasterMute {
                mix,
                muted: Some(muted),
            });
            invocation.return_value(None);
        }
        "ToggleMasterMute" => {
            let Some((mix,)) = params.get::<(String,)>() else {
                return invalid(invocation, "expected (s mix)");
            };
            let Some(mix) = parse_mix(&mix) else {
                return invalid(invocation, "unknown mix (see ListMixes)");
            };
            (deps.perform)(ControlAction::SetMasterMute { mix, muted: None });
            let muted = master_muted(&deps.config.borrow(), mix);
            invocation.return_value(Some(&(muted,).to_variant()));
        }
        "ListMidiProfiles" => {
            let cfg = deps.config.borrow();
            let rows: Vec<(u64, String)> = cfg
                .midi
                .profiles
                .iter()
                .map(|p| (p.id, p.name.clone()))
                .collect();
            invocation.return_value(Some(&(rows,).to_variant()));
        }
        "SelectMidiProfile" => {
            let Some((id,)) = params.get::<(u64,)>() else {
                return invalid(invocation, "expected (t id)");
            };
            if deps.config.borrow().midi.profile(id).is_none() {
                return invalid(invocation, "unknown profile id");
            }
            (deps.perform)(ControlAction::SelectMidiProfile { id });
            invocation.return_value(None);
        }
        _ => invocation.return_error(gio::DBusError::UnknownMethod, "unknown method"),
    }
}
