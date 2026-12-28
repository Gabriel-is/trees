//! Home-network sharing in the window (the server is in src/share/): the
//! Tools menu items, the Shared links window, the Phone window with its QR
//! code, the Accept / Decline prompt for files sent here, and downloads in
//! the status bar.

use std::sync::Arc;

use super::*;
use crate::share::{self, TState, Transfer};

#[derive(Default)]
pub struct ShareUi {
    pub links_open: bool,
    pub phone_open: bool,
    /// The phone link the QR texture was made for.
    qr: Option<(String, egui::TextureHandle)>,
    /// "Use another computer's key" box.
    key_edit: String,
    /// A link copied while sharing was still starting: copy it once it's up.
    pending_copy: Option<String>,
    /// Transfers dismissed from the status bar (still in the window).
    hidden: Vec<String>,
    /// Free space in Downloads, worked out once per offer shown.
    free_for: Option<(String, Option<u64>)>,
    /// The question on screen and since when (it came up unasked).
    up: Option<(String, f64)>,
}

/// A question from another device takes no yes before it has been up this
/// long: a click or key meant for something else mustn't land on it.
const READ_FIRST: f64 = 0.8;

/// `bytes` / `total` as "1.2 GB of 4.0 GB".
fn progress_text(got: u64, total: u64) -> String {
    format!("{} of {}", human_size(got), human_size(total))
}

/// "23 h left", "40 min left".
pub fn time_left(expires: u64, now: u64) -> String {
    let s = expires.saturating_sub(now);
    if s >= 2 * 3600 {
        format!("{} h left", s / 3600)
    } else if s >= 60 {
        format!("{} min left", s / 60)
    } else {
        "ending".into()
    }
}

/// "just now", "5 min ago", "3 h ago", "12 days ago".
fn time_ago(then: u64, now: u64) -> String {
    match now.saturating_sub(then) {
        s if s < 15 * 60 => "just now".into(),
        s if s < 2 * 3600 => format!("{} min ago", s / 60),
        s if s < 48 * 3600 => format!("{} h ago", s / 3600),
        s => format!("{} days ago", s / 86400),
    }
}

/// A QR code for `text` as an image, `scale` pixels per module, with a
/// quiet zone, dark on white (phones read that best).
pub fn qr_image(text: &str, scale: usize) -> Option<egui::ColorImage> {
    let code = qrcode::QrCode::new(text.as_bytes()).ok()?;
    let w = code.width();
    let colors = code.to_colors();
    let quiet = 3;
    let n = (w + quiet * 2) * scale;
    let mut px = vec![Color32::WHITE; n * n];
    for y in 0..w {
        for x in 0..w {
            if colors[y * w + x] == qrcode::Color::Dark {
                for dy in 0..scale {
                    let row = ((y + quiet) * scale + dy) * n;
                    for dx in 0..scale {
                        px[row + (x + quiet) * scale + dx] = Color32::BLACK;
                    }
                }
            }
        }
    }
    Some(egui::ColorImage { size: [n, n], pixels: px })
}

/// One download: progress and its buttons (`full`: the window's row; else
/// the status bar's, where × only hides it). Show in folder and Pass it on
/// come back as actions.
fn transfer_row(ui: &mut egui::Ui, th: &Theme, t: &Arc<Transfer>, full: bool, share_on: bool, hidden: &mut Vec<String>) -> Option<Action> {
    let o = &t.offer;
    let mut out = None;
    ui.horizontal(|ui| match t.state() {
        TState::Running => {
            ui.label(RichText::new(format!("Receiving {} from {}", truncate(&o.name, 30), o.from)).color(th.text_weak));
            ui.add(egui::ProgressBar::new(t.fraction()).desired_width(140.0).desired_height(8.0).corner_radius(4.0));
            ui.label(RichText::new(progress_text(t.got.load(std::sync::atomic::Ordering::Relaxed), o.size)).color(th.text_faint));
            if ui.small_button("Stop").on_hover_text("Resume picks up where it stopped").clicked() {
                t.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        TState::Paused(why) => {
            ui.label(RichText::new(format!("{} paused: {why}", truncate(&o.name, 30))).color(th.warn));
            if ui.small_button("Resume").clicked() {
                share::resume(t);
            }
            if ui.small_button("Remove").on_hover_text("Drops the partly downloaded file").clicked() {
                share::forget(t);
            }
        }
        TState::Done(path) => {
            ui.label(RichText::new(format!("Received {}", truncate(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), 34))).color(th.good));
            if ui.small_button("Show in folder").clicked() {
                out = Some(Action::Reveal(path.clone()));
            }
            ui.menu_button("Pass it on", |ui| {
                let devices = share::devices();
                if !share_on {
                    ui.add_enabled(false, egui::Button::new("Turn on Tools → Share on home network"));
                } else if devices.is_empty() {
                    ui.add_enabled(false, egui::Button::new("No other trees found yet"));
                }
                for d in devices {
                    if ui.button(&d.name).clicked() {
                        out = Some(Action::SendTo { path: path.clone(), device: d.id.clone() });
                        ui.close_menu();
                    }
                }
            });
            if ui.small_button(if full { "Clear" } else { "×" }).on_hover_text("Take it off the list (the file stays)").clicked() {
                if full {
                    share::forget(t);
                } else {
                    hidden.push(o.id.clone());
                }
            }
        }
    });
    out
}

/// Downloads in the status bar, after the item counts.
pub fn share_status(ui: &mut egui::Ui, th: &Theme, s: &mut ShareUi, share_on: bool, actions: &mut Vec<Action>) {
    let shown: Vec<Arc<Transfer>> = share::transfers().into_iter().filter(|t| !s.hidden.contains(&t.offer.id)).rev().take(2).collect();
    for t in shown {
        if let Some(a) = transfer_row(ui, th, &t, false, share_on, &mut s.hidden) {
            actions.push(a);
        }
    }
}

impl App {
    /// Every frame: keep the server matching the settings, show its notes.
    pub(super) fn share_tick(&mut self, ctx: &egui::Context) {
        if let Some(network) = share::tick(&self.settings, ctx) {
            self.share_on_network(network);
        }
        for n in share::take_notes() {
            self.toast(n);
        }
        if let Some(token) = self.share.pending_copy.clone() {
            if let Some(base) = share::base_url() {
                ctx.copy_text(share::link_url(&base, &token));
                self.toast("Share link copied. It works on your home network for 24 hours.");
                self.share.pending_copy = None;
            } else if let Some(p) = share::problem() {
                self.toast(format!("Can't share: {p}"));
                self.share.pending_copy = None;
            }
        }
        if share::transfers().iter().any(|t| t.is_running()) {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
    }

    pub(super) fn set_sharing(&mut self, on: bool) {
        if on && self.settings.share_key.is_empty() {
            self.settings.share_key = share::new_key();
        }
        self.settings.share_on = on;
        if on {
            // Turned on here: this network is one to share on.
            self.settings.share_networks_set = true;
            share::enabled_here();
        }
        self.save_soon();
    }

    /// Remember a network (share/netid.rs) as one to share on.
    fn share_on_network(&mut self, id: String) {
        let known = &mut self.settings.share_networks;
        known.retain(|k| *k != id);
        known.push(id);
        let extra = known.len().saturating_sub(share::netid::MAX_NETWORKS);
        known.drain(..extra);
        self.settings.share_networks_set = true;
        self.save_soon();
    }

    /// Paused on a network it wasn't turned on in: one click shares here too.
    fn share_here_button(&mut self, ui: &mut egui::Ui) {
        let Some(id) = share::paused_on().filter(|_| self.settings.share_on) else { return };
        let tip = format!("Sharing only runs on networks you turned it on in, and this one ({}) isn't one yet. Only do this where you trust the other people on the Wi-Fi.", share::netid::label(&id));
        if ui.button("Share on this network too").on_hover_text(tip).clicked() {
            self.share_on_network(id);
            share::enabled_here();
        }
    }

    /// The Tools menu's sharing items.
    pub(super) fn share_menu_items(&mut self, ui: &mut egui::Ui) {
        let mut on = self.settings.share_on;
        if ui.checkbox(&mut on, "Share on home network").on_hover_text("Share links, Send to other computers running trees, and the phone page. Off: nothing on the network can reach trees.").changed() {
            self.set_sharing(on);
        }
        self.share_here_button(ui);
        if ui.add(egui::Button::new("Shared links…")).clicked() {
            self.share.links_open = true;
            ui.close_menu();
        }
        if ui.add(egui::Button::new("Phone…")).on_hover_text("A QR code: the phone can send files here and download what's shared").clicked() {
            if !self.settings.share_on {
                self.set_sharing(true);
            }
            self.share.phone_open = true;
            ui.close_menu();
        }
    }

    /// Right-click → Copy share link.
    pub(super) fn copy_share_link(&mut self, path: &Path, ctx: &egui::Context) {
        if path.is_dir() {
            self.toast("Only single files can be shared, not folders");
            return;
        }
        match share::create_link(path, None) {
            Ok(link) => match share::base_url() {
                Some(base) => {
                    ctx.copy_text(share::link_url(&base, &link.token));
                    self.toast("Share link copied. It works on your home network for 24 hours.");
                }
                None => {
                    if !self.settings.share_on {
                        self.set_sharing(true);
                        self.toast("Sharing on the home network is now on");
                    }
                    self.share.pending_copy = Some(link.token);
                }
            },
            Err(e) => self.toast(e),
        }
    }

    pub(super) fn send_to(&mut self, path: &Path, device: &str) {
        if path.is_dir() {
            self.toast("Only single files can be sent, not folders");
            return;
        }
        share::send_to(path, device);
    }

    /// Whether the question `what` has been in front long enough to be
    /// answered. trees' own questions go first: one Escape mustn't answer two.
    fn up_long_enough(&mut self, what: &str, ctx: &egui::Context) -> bool {
        let behind = self.confirm.is_some() || self.quit == super::Quit::Asking;
        if behind || !ctx.input(|i| i.focused) || self.share.up.as_ref().is_none_or(|u| u.0 != what) {
            self.share.up = Some((what.to_string(), self.now));
        }
        let ready = self.share.up.as_ref().is_some_and(|u| self.now - u.1 >= READ_FIRST);
        if !ready {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        ready
    }

    pub(super) fn share_windows(&mut self, ctx: &egui::Context) {
        if share::pairing().is_none() && share::first_offer().is_none() {
            self.share.up = None;
        }
        self.pair_prompt(ctx);
        self.offer_prompt(ctx);
        if self.share.links_open {
            self.links_window(ctx);
        }
        if self.share.phone_open {
            self.phone_window(ctx);
        }
    }

    /// Pairing with another trees (the first Send to it, either way): both
    /// screens show a code; Pair only if they match.
    fn pair_prompt(&mut self, ctx: &egui::Context) {
        let Some(p) = share::pairing() else { return };
        let th = self.theme;
        let ready = self.up_long_enough(&p.code, ctx);
        let mut answer = None;
        modal(ctx, &th, "share-pair", |ui| {
            ui.heading(if p.incoming { format!("Pair with {}?", p.name) } else { format!("Pairing with {}", p.name) });
            ui.add_space(8.0);
            ui.label(RichText::new("Check that the other computer shows this same code:").color(th.text_weak));
            ui.label(RichText::new(&p.code).monospace().size(28.0).strong().color(th.text));
            ui.add_space(6.0);
            ui.label(RichText::new("If the codes differ, press Cancel: another device is pretending to be it.").color(th.text_weak));
            if p.again && p.incoming {
                ui.add_space(6.0);
                ui.label(RichText::new(format!("You're already paired with {}. Pairing again replaces that, which is only needed if trees was reset there.", p.name)).color(th.warn));
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(ready, egui::Button::new(RichText::new("Pair").color(Color32::WHITE)).fill(th.accent)).clicked() {
                    answer = Some(true);
                }
                if ui.button("Cancel").clicked() || (ready && ui.input(|i| i.key_pressed(Key::Escape))) {
                    answer = Some(false);
                }
            });
        });
        if let Some(a) = answer {
            share::answer_pairing(&p, a);
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
    }

    /// Someone sent a file: Accept or Decline.
    fn offer_prompt(&mut self, ctx: &egui::Context) {
        let Some(o) = share::first_offer() else { return };
        let th = self.theme;
        if self.share.free_for.as_ref().is_none_or(|(id, _)| *id != o.id) {
            self.share.free_for = Some((o.id.clone(), share::free_space(&share::hub().downloads)));
        }
        let free = self.share.free_for.as_ref().and_then(|f| f.1);
        let fits = free.is_none_or(|f| f > o.size);
        // One question at a time: the pairing one is on top.
        let ready = share::pairing().is_none() && self.up_long_enough(&o.id, ctx);
        let mut answer = None;
        modal(ctx, &th, "share-offer", |ui| {
            ui.heading(format!("{} wants to send you a file", o.from));
            ui.add_space(8.0);
            ui.label(RichText::new(&o.name).strong().color(th.text));
            ui.label(RichText::new(human_size(o.size)).color(th.text_weak));
            ui.add_space(6.0);
            ui.label(RichText::new("It goes into your Downloads folder.").color(th.text_weak));
            if !fits {
                ui.label(RichText::new("There isn't enough free space in Downloads for it.").color(th.warn));
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(fits && ready, egui::Button::new(RichText::new("Accept").color(Color32::WHITE)).fill(th.accent)).clicked() {
                    answer = Some(true);
                }
                if ui.button("Decline").clicked() || (ready && ui.input(|i| i.key_pressed(Key::Escape))) {
                    answer = Some(false);
                }
            });
        });
        if let Some(a) = answer {
            share::answer_offer(&o.id, a);
        }
    }

    fn sharing_line(&mut self, ui: &mut egui::Ui) {
        let th = self.theme;
        ui.horizontal_wrapped(|ui| {
            let mut on = self.settings.share_on;
            if ui.checkbox(&mut on, "Share on home network").changed() {
                self.set_sharing(on);
            }
            if let Some(base) = share::base_url() {
                ui.label(RichText::new(format!("on at {base}")).color(th.text_weak));
            } else if self.settings.share_on {
                match share::problem() {
                    Some(p) => ui.label(RichText::new(p).color(th.warn)),
                    None => ui.label(RichText::new("starting…").color(th.text_weak)),
                };
            } else {
                ui.label(RichText::new("off: links don't open and nothing can reach trees").color(th.text_weak));
            }
            self.share_here_button(ui);
        });
    }

    fn links_window(&mut self, ctx: &egui::Context) {
        let th = self.theme;
        let screen = ctx.screen_rect();
        let mut open = true;
        let now = crate::share::links::now_secs();
        egui::Window::new("Shared links")
            .open(&mut open)
            .collapsible(false)
            .default_width(600.0_f32.min(screen.width() - 40.0))
            .max_width(screen.width() - 40.0)
            .max_height(screen.height() - 80.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                    self.sharing_line(ui);
                    ui.add_space(4.0);
                    // This computer's name and the home key.
                    egui::Grid::new("share-id").num_columns(2).spacing(vec2(12.0, 6.0)).show(ui, |ui| {
                        ui.label(RichText::new("This computer").color(th.text_weak));
                        let mut name = if self.settings.share_name.is_empty() { share::computer_name() } else { self.settings.share_name.clone() };
                        if ui.add(egui::TextEdit::singleline(&mut name).desired_width(220.0)).changed() {
                            self.settings.share_name = if name.trim() == share::computer_name() { String::new() } else { name.chars().take(40).collect() };
                            self.save_soon();
                        }
                        ui.end_row();
                        ui.label(RichText::new("Home key").color(th.text_weak));
                        ui.horizontal(|ui| {
                            let key = if self.settings.share_key.is_empty() { "(made when sharing is turned on)".to_string() } else { self.settings.share_key.clone() };
                            ui.label(RichText::new(key).monospace().color(th.text));
                            if !self.settings.share_key.is_empty() && ui.button("Copy").clicked() {
                                ui.ctx().copy_text(self.settings.share_key.clone());
                                self.toast("Home key copied");
                            }
                            if ui.button("New key").on_hover_text("Signs out every phone; they scan the code again").clicked() {
                                self.settings.share_key = share::new_key();
                                self.share.qr = None;
                                self.save_soon();
                            }
                        });
                        ui.end_row();
                        ui.label(RichText::new("Use a key").color(th.text_weak));
                        ui.horizontal(|ui| {
                            ui.add(egui::TextEdit::singleline(&mut self.share.key_edit).hint_text("another computer's key").desired_width(180.0));
                            let k: String = self.share.key_edit.trim().to_uppercase();
                            let problem = share::key_problem(&k);
                            if ui.add_enabled(problem.is_none(), egui::Button::new("Use")).on_disabled_hover_text(problem.unwrap_or("")).clicked() {
                                self.settings.share_key = k;
                                self.share.key_edit.clear();
                                self.share.qr = None;
                                self.save_soon();
                                self.toast("This computer now uses that home key");
                            }
                        });
                        ui.end_row();
                    });
                    if let Some(p) = share::key_problem(&self.settings.share_key).filter(|_| !self.settings.share_key.is_empty()) {
                        ui.label(RichText::new(format!("{p}, so it doesn't open anything. Press New key.")).color(th.warn));
                    }
                    ui.label(RichText::new("Phones sign in with the QR code (Tools → Phone). Computers pair the first time one sends to the other (a code shows on both). The home key is for scripts of your own; a new one signs every phone out.").color(th.text_weak));
                    let phones = share::signed_in_phones();
                    if !phones.is_empty() {
                        ui.add_space(4.0);
                        ui.label(RichText::new("Signed-in phones").strong());
                        for p in phones {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&p.name).color(th.text));
                                ui.label(RichText::new(format!("signed in {}, last used {}", time_ago(p.created, now), time_ago(p.last_used, now))).color(th.text_weak));
                                if ui.small_button("Forget").on_hover_text("Signs it out; it has to scan the code again").clicked() {
                                    share::forget_phone(&p.id);
                                }
                            });
                        }
                    }
                    let peers = share::paired();
                    if !peers.is_empty() {
                        ui.add_space(4.0);
                        ui.label(RichText::new("Paired computers").strong());
                        for p in peers {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&p.name).color(th.text));
                                if ui.small_button("Forget").on_hover_text("It will have to pair again to send or receive").clicked() {
                                    share::forget_peer(&p.id);
                                }
                            });
                        }
                    }
                    ui.add_space(8.0);
                    ui.separator();
                    ui.label(RichText::new("Links").strong());
                    let links = share::live_links();
                    if links.is_empty() {
                        ui.label(RichText::new("No links yet. Right-click a file → Copy share link.").color(th.text_weak));
                    }
                    let base = share::base_url();
                    let mut revoke = None;
                    egui::Grid::new("share-links").num_columns(4).striped(true).spacing(vec2(14.0, 6.0)).show(ui, |ui| {
                        for l in &links {
                            let what = match &l.sent_to {
                                Some(d) => format!("{}  (sent to {d})", truncate(&l.name, 34)),
                                None => truncate(&l.name, 44),
                            };
                            ui.label(RichText::new(what).color(th.text)).on_hover_text(l.path.display().to_string());
                            ui.label(RichText::new(format!("{} download{}", l.downloads, if l.downloads == 1 { "" } else { "s" })).color(th.text_weak));
                            ui.label(RichText::new(time_left(l.expires, now)).color(th.text_weak));
                            ui.horizontal(|ui| {
                                if let Some(b) = &base {
                                    let url = share::link_url(b, &l.token);
                                    if ui.button("Copy link").on_hover_text(&url).clicked() {
                                        ui.ctx().copy_text(url);
                                        self.toast("Share link copied");
                                    }
                                }
                                if ui.button("Revoke").on_hover_text("The link stops working now").clicked() {
                                    revoke = Some(l.token.clone());
                                }
                            });
                            ui.end_row();
                        }
                    });
                    if let Some(t) = revoke {
                        share::revoke(&t);
                    }
                    let transfers = share::transfers();
                    if !transfers.is_empty() {
                        ui.add_space(8.0);
                        ui.separator();
                        ui.label(RichText::new("Received").strong());
                        for t in transfers.iter().rev() {
                            self.transfer_row(ui, t);
                        }
                    }
                });
            });
        self.share.links_open = open;
    }

    /// One download in the window: progress and its buttons.
    fn transfer_row(&mut self, ui: &mut egui::Ui, t: &Arc<Transfer>) {
        let mut hidden = Vec::new();
        if let Some(a) = transfer_row(ui, &self.theme, t, true, self.settings.share_on, &mut hidden) {
            self.actions.push(a);
        }
    }

    fn phone_window(&mut self, ctx: &egui::Context) {
        let th = self.theme;
        let screen = ctx.screen_rect();
        let mut open = true;
        let url = if self.settings.share_key.is_empty() { None } else { share::phone_url() };
        if let Some(u) = &url {
            // The code changes when it's used or runs out.
            ctx.request_repaint_after(std::time::Duration::from_secs(10));
            if self.share.qr.as_ref().is_none_or(|(x, _)| x != u) {
                self.share.qr = qr_image(u, 6).map(|img| (u.clone(), ctx.load_texture("share-qr", img, egui::TextureOptions::NEAREST)));
            }
        }
        egui::Window::new("Phone")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(340.0_f32.min(screen.width() - 40.0))
            .max_height(screen.height() - 80.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().auto_shrink([true, true]).show(ui, |ui| {
                    match (&url, &self.share.qr) {
                        (Some(u), Some((_, tex))) => {
                            ui.label("Scan with the phone's camera (same Wi-Fi):");
                            ui.add_space(6.0);
                            let side = 240.0_f32.min(screen.height() - 260.0).max(140.0);
                            ui.vertical_centered(|ui| {
                                ui.add(egui::Image::new(tex).fit_to_exact_size(vec2(side, side)).corner_radius(6.0));
                            });
                            ui.add_space(6.0);
                            ui.label(RichText::new("The phone can send files into Downloads here, and download what's shared. Each code signs in one phone, within a few minutes; the next one shows by itself.").color(th.text_weak));
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                if ui.button("Copy the link").clicked() {
                                    ui.ctx().copy_text(u.clone());
                                    self.toast("Phone link copied (it signs one device in, once: send it only to your own)");
                                }
                                if ui.button("New code").on_hover_text("Signs out every phone and makes a new code").clicked() {
                                    share::forget_all_phones();
                                    self.toast("Every phone is signed out. Scan the new code to sign in again");
                                }
                            });
                        }
                        _ => {
                            self.sharing_line(ui);
                            ui.add_space(6.0);
                            ui.label(RichText::new("The QR code shows once sharing is on.").color(th.text_weak));
                        }
                    }
                });
            });
        self.share.phone_open = open;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_codes_render_square_with_a_quiet_zone() {
        let img = qr_image("http://192.168.1.20:47640/phone?code=0123456789abcdef0123456789abcdef", 4).unwrap();
        assert_eq!(img.size[0], img.size[1]);
        assert_eq!(img.pixels[0], Color32::WHITE, "quiet zone");
        assert!(img.pixels.iter().any(|p| *p == Color32::BLACK));
    }

    #[test]
    fn time_left_reads_simply() {
        assert_eq!(time_left(100 + 24 * 3600, 100), "24 h left");
        assert_eq!(time_left(100 + 30 * 60, 100), "30 min left");
        assert_eq!(time_left(100, 200), "ending");
        assert_eq!(time_ago(1000, 1030), "just now");
        assert_eq!(time_ago(0, 3600), "60 min ago");
        assert_eq!(time_ago(0, 5 * 3600), "5 h ago");
        assert_eq!(time_ago(0, 3 * 86400), "3 days ago");
    }
}
