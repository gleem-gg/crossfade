//! The About dialog. Its Legal page lists the licenses of the libraries
//! Crossfade uses and of every Rust crate compiled into it (collected by
//! `build.rs`).

use adw::prelude::*;
use gtk::glib;

const CRATE_LICENSES: &str = include_str!(concat!(env!("OUT_DIR"), "/crate-licenses.json"));

/// Libraries that are linked, not compiled in.
const LIBRARIES: &[(&str, gtk::License)] = &[
    ("GTK", gtk::License::Lgpl21),
    ("libadwaita", gtk::License::Lgpl21),
    ("GLib", gtk::License::Lgpl21),
    #[cfg(target_os = "linux")]
    ("PulseAudio Client Library", gtk::License::Lgpl21),
    #[cfg(target_os = "linux")]
    ("ALSA Library", gtk::License::Lgpl21),
];

pub fn open(parent: &impl IsA<gtk::Widget>, version: &str) {
    let dialog = adw::AboutDialog::builder()
        .application_name("Gleem Crossfade")
        .application_icon("gg.gleem.Crossfade")
        .developer_name("René Preuß")
        // libadwaita renders the Legal page as Pango markup without
        // escaping it; a bare "&" would leave the page empty.
        .copyright(glib::markup_escape_text(
            "© 2026 Anikeen UG (haftungsbeschränkt) & Co. KG",
        ))
        .version(version)
        .comments(
            "Multi-mix virtual audio mixer. \
             Route hardware inputs and applications into independent \
             monitor, stream and any number of other mixes.",
        )
        .license_type(gtk::License::Apache20)
        .build();
    for (name, license) in LIBRARIES {
        dialog.add_legal_section(name, None, *license, None);
    }
    #[cfg(windows)]
    dialog.add_legal_section(
        "Other Included Libraries",
        None,
        gtk::License::Custom,
        Some(
            "THIRD-PARTY-NOTICES.txt and the licenses folder, where Crossfade \
             is installed, have the licenses of all included libraries.",
        ),
    );
    for (crates, license) in crate_licenses() {
        dialog.add_legal_section(
            &crates.join(", "),
            None,
            gtk::License::Custom,
            Some(&glib::markup_escape_text(&license)),
        );
    }
    dialog.present(Some(parent));
}

/// The crates under each license text.
fn crate_licenses() -> Vec<(Vec<String>, String)> {
    serde_json::from_str(CRATE_LICENSES).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_licenses_are_complete() {
        let licenses = crate_licenses();
        let has = |name: &str| {
            let prefix = format!("{name} ");
            licenses.iter().any(|(c, _)| c.iter().any(|c| c.starts_with(&prefix)))
        };
        assert!(has("gtk4") && has("libadwaita") && has("serde"));
        #[cfg(target_os = "linux")]
        assert!(!has("minisign-verify"));
        // Only used by tests, by build scripts, and Crossfade itself.
        assert!(!has("minisign") && !has("embed-resource") && !has("gleem-crossfade"));
        for (crates, text) in &licenses {
            // A crate without a license file would only name its license.
            assert!(text.len() > 200, "no license text for {crates:?}");
            let markup = glib::markup_escape_text(text);
            assert!(gtk::pango::parse_markup(&markup, '\0').is_ok(), "{crates:?}");
        }
    }
}
