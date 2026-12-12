use std::cell::RefCell;

use adw::prelude::*;
use gtk::glib;

use crate::config::{Assignment, ChannelConfig, Config, MixConfig};

/// Sidebar summarizing the mixes and what feeds each channel.
pub struct Sidebar {
    pub root: gtk::ScrolledWindow,
    outputs_group: adw::PreferencesGroup,
    mix_rows: RefCell<Vec<(adw::ActionRow, gtk::Image)>>,
    channels_group: adw::PreferencesGroup,
    channel_rows: RefCell<Vec<adw::ActionRow>>,
}

impl Sidebar {
    pub fn new() -> Self {
        let outputs_group = adw::PreferencesGroup::builder()
            .title("Mixes")
            .build();

        let channels_group = adw::PreferencesGroup::builder()
            .title("Channel Assignments")
            .build();

        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(24)
            .margin_top(12)
            .margin_bottom(24)
            .margin_start(12)
            .margin_end(12)
            .build();
        content.append(&outputs_group);
        content.append(&channels_group);

        let root = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&content)
            .build();

        Self {
            root,
            outputs_group,
            mix_rows: RefCell::new(Vec::new()),
            channels_group,
            channel_rows: RefCell::new(Vec::new()),
        }
    }

    /// `mix_where` says where a mix can be found ("Routed to …", "“…”
    /// microphone"); `describe` what feeds a channel.
    pub fn update(
        &self,
        config: &Config,
        mix_where: &dyn Fn(&MixConfig) -> String,
        describe: &dyn Fn(&ChannelConfig) -> String,
    ) {
        {
            let mut rows = self.mix_rows.borrow_mut();
            while rows.len() > config.mixes.len() {
                if let Some((row, _)) = rows.pop() {
                    self.outputs_group.remove(&row);
                }
            }
            while rows.len() < config.mixes.len() {
                let row = adw::ActionRow::new();
                let icon = gtk::Image::new();
                row.add_prefix(&icon);
                self.outputs_group.add(&row);
                rows.push((row, icon));
            }
            for ((row, icon), mix) in rows.iter().zip(&config.mixes) {
                row.set_title(&glib::markup_escape_text(&mix.name));
                row.set_subtitle(&glib::markup_escape_text(&mix_where(mix)));
                icon.set_icon_name(Some(super::mix_icon(mix)));
            }
        }

        let mut rows = self.channel_rows.borrow_mut();
        while rows.len() > config.channels.len() {
            if let Some(row) = rows.pop() {
                self.channels_group.remove(&row);
            }
        }
        while rows.len() < config.channels.len() {
            let row = adw::ActionRow::new();
            self.channels_group.add(&row);
            rows.push(row);
        }
        for (row, ch) in rows.iter().zip(&config.channels) {
            row.set_title(&glib::markup_escape_text(&ch.name));
            let subtitle = match &ch.assignment {
                None => "No input".to_string(),
                Some(Assignment::CatchAll) => {
                    "Every app not assigned to another channel".to_string()
                }
                Some(_) => describe(ch),
            };
            row.set_subtitle(&glib::markup_escape_text(&subtitle));
        }
    }
}
