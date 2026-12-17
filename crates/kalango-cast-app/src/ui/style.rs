//! Copied from the Kalango Mind app (know-app) to keep the sibling apps identical.
//! The window's look: the KalangoOS tokens (dark and light, the design's own `tokens-dark.css` / `tokens-light.css`,
//! vendored in `design/tokens/` and included as they are), Inter and JetBrains Mono, no shadows, radii 8 (window,
//! panels) / 6 (cards) / 4 (controls, chips); circles only for dots, switches and the window controls. Loaded at
//! `STYLE_PROVIDER_PRIORITY_USER + 1` so a desktop theme in `~/.config/gtk-4.0` cannot round the buttons or strip
//! their padding (KalangoOS CSS traps).
//! Structure and rules adapted from kalango-train's `style.rs` (kalango-mind-app); the window class is `mind`.

/// Dark tokens (`tokens-dark.css`, as exported by the design).
pub const DARK: &str = include_str!("../../../../design/tokens/tokens-dark.css");

/// Light tokens (`tokens-light.css`).
pub const LIGHT: &str = include_str!("../../../../design/tokens/tokens-light.css");

/// Selection colour, derived from the accent (not a token of its own in the design files).
const SELECT_DARK: &str = "@define-color k_select alpha(#A5A1E2, 0.18);\n";
const SELECT_LIGHT: &str = "@define-color k_select alpha(#34CB79, 0.18);\n";

/// The rules (the same for both themes; colours only through the tokens above).
pub const RULES: &str = r#"
window.cast { padding: 0; margin: 0; background: @k_bg; color: @k_text; font-family: "Inter", "Inter Variable", sans-serif; font-size: 12px; box-shadow: none; border-radius: 8px; border: 1px solid @k_border; }
window.cast.maximized, window.cast.fullscreen, window.cast.tiled { border-radius: 0; }
window.cast * { outline-color: alpha(@k_accent, 0.6); }
window.cast-dialog { background: @k_bg; color: @k_text; font-family: "Inter", "Inter Variable", sans-serif; font-size: 12px; box-shadow: none; border-radius: 8px; border: 1px solid @k_border; }
label { color: inherit; }
.mono { font-family: "JetBrains Mono", "DejaVu Sans Mono", monospace; font-size: 12px; }
.muted { color: @k_muted; }
.dim { color: @k_dim; }
.text2 { color: @k_text2; }
.t10 { font-size: 10px; }
.t11 { font-size: 11px; }
.t12 { font-size: 12px; }
.t13 { font-size: 13px; }
.medium { font-weight: 500; }
.semibold { font-weight: 600; }
.title22 { font-size: 22px; font-weight: 600; }
.tnum { font-feature-settings: "tnum"; }

/* rail (64 px) */
.rail { background: @k_base; border-right: 1px solid @k_border; padding: 12px 9px; border-top-left-radius: 8px; border-bottom-left-radius: 8px; }
window.cast.maximized .rail, window.cast.tiled .rail { border-radius: 0; }
.rail .divider { background: @k_border; min-height: 1px; min-width: 28px; }
button.nav { min-width: 44px; min-height: 40px; padding: 0; border-radius: 4px; background: transparent; border: none; box-shadow: none; color: @k_text; }
button.nav:hover { background: alpha(@k_text, 0.06); }
button.nav.selected { background: @k_select; }
.nav-marker { background: @k_accent; border-radius: 2px; min-width: 3px; min-height: 16px; }
.dot { background: @k_accent; border-radius: 99px; min-width: 6px; min-height: 6px; }

/* toolbar (48 px) */
window.cast windowhandle, window.cast headerbar { background: transparent; box-shadow: none; border: none; }
.toolbar { min-height: 48px; border-spacing: 0; padding: 0 10px 0 12px; background: @k_bg; color: @k_text; }
.toolbar.narrow { padding: 0 10px 0 12px; }
.app-title { font-size: 13px; font-weight: 600; }
.searchbox { background: @k_field; border: 1px solid @k_border; border-radius: 4px; min-height: 30px; padding: 0 8px 0 10px; }
.searchbox entry, .searchbox text { background: transparent; border: none; box-shadow: none; outline: none; min-height: 0; padding: 0; color: @k_text; font-size: 12px; }
.searchbox entry > text > placeholder, .searchbox placeholder { color: @k_muted; }
.kbd { background: @k_control; border-radius: 4px; padding: 1px 6px; color: @k_muted; font-size: 12px; font-weight: 600; }
.searchbox .kbd { min-height: 15px; }
button.toolbtn { min-width: 30px; min-height: 30px; padding: 0; border-radius: 4px; background: transparent; border: none; box-shadow: none; color: @k_text2; }
button.toolbtn:hover { background: @k_control; }
button.winctl { min-width: 16px; min-height: 16px; margin: 0; padding: 0; border-radius: 99px; background: @k_surface2; border: none; box-shadow: none; color: @k_text; }
button.winctl:hover { background: @k_raised; }
button.winctl.close:hover { background: @k_red; color: @k_accent_fg; }
menubutton.pagesel > button { min-height: 30px; padding: 0 8px 0 10px; border-radius: 4px; background: @k_surface2; border: none; box-shadow: none; color: @k_text; font-size: 12px; font-weight: 600; }
menubutton.toolbtn > button { min-width: 30px; min-height: 30px; margin: 0; padding: 0; border-radius: 4px; background: transparent; border: none; box-shadow: none; color: @k_text2; }
menubutton.toolbtn > button:hover, menubutton.pagesel > button:hover { background: @k_control; }
menubutton.btnflat > button { min-height: 36px; padding: 0 16px; border-radius: 4px; font-size: 13px; font-weight: 600; box-shadow: none; border: none; background: transparent; color: @k_text; }
menubutton.btnflat > button:hover { background: @k_control; }
button.pagesel { min-height: 30px; padding: 0 8px 0 10px; border-radius: 4px; background: @k_surface2; border: none; box-shadow: none; color: @k_text; font-size: 12px; font-weight: 600; }
button.pagesel:hover { background: @k_raised; }

/* content */
.content { padding: 0 10px 10px 10px; }
.panel { background: @k_surface; border-radius: 8px; }
.panel-header { min-height: 44px; padding: 0 12px 0 14px; border-bottom: 1px solid @k_border; }
.panel-title { font-size: 13px; font-weight: 600; }
.panel-body { padding: 12px; }
.page { padding: 10px 12px; }
.page-header { padding: 4px 4px 8px 4px; }

/* cards */
.card { background: @k_surface; border: 1px solid @k_border; border-radius: 6px; padding: 12px; }
.card.flush { padding: 0; }
.card-title { font-size: 12px; font-weight: 600; }
.metric .metric-label { font-size: 11px; color: @k_muted; }
.metric .metric-value { font-size: 22px; font-weight: 600; font-feature-settings: "tnum"; }
.metric .metric-note { font-size: 11px; color: @k_dim; }
.metric-value.warn { color: @k_gold; }
.metric-value.ok { color: @k_teal; }
.metric-value.error { color: @k_coral; }
.metric-value.accent { color: @k_accent_text; }

/* chips (19 px) */
.chip { min-height: 15px; padding: 2px 6px; border-radius: 4px; font-size: 11px; font-weight: 500; background: @k_control; border: 1px solid @k_border; color: @k_text2; }
.chip.ok { background: @k_surface2; border-color: @k_teal; color: @k_teal; }
.chip.warn { background: @k_surface2; border-color: @k_gold; color: @k_gold; }
.chip.error { background: @k_surface2; border-color: @k_coral; color: @k_coral; }
.chip.info { background: @k_surface2; border-color: @k_blue; color: @k_blue; }
.chip.accent { background: @k_surface2; border-color: @k_accent; color: @k_accent_text; }
.chip.muted { color: @k_muted; }
button.chip { min-height: 15px; box-shadow: none; }
button.chip:hover { background: @k_raised; }
button.chip.active { background: @k_surface2; border-color: @k_teal; color: @k_teal; }

/* buttons (36 px) */
button.btn { min-height: 36px; padding: 0 16px; border-radius: 4px; font-size: 13px; font-weight: 600; box-shadow: none; border: none; background: transparent; color: @k_text; }
button.btn:hover { background: @k_control; }
button.btn.primary { background: @k_accent; color: @k_accent_fg; }
button.btn.primary:hover { background: shade(@k_accent, 1.06); }
button.btn.secondary { background: @k_surface2; }
button.btn.secondary:hover { background: @k_raised; }
button.btn.danger { background: @k_coral; color: @k_accent_fg; }
button.btn.small { min-height: 28px; padding: 0 12px; font-size: 12px; }
button.btn:disabled { background: @k_control2; color: @k_dim; }
button.btn.flat:disabled { background: transparent; }
window.cast button.flat, window.cast-dialog button.flat { color: @k_text; box-shadow: none; border: none; background-image: none; }
window.cast button.flat:not(.btn) { background: transparent; }
window.cast button.flat:not(.btn):hover { background: alpha(@k_raised, 0.5); }
button.litem { padding: 8px 12px; border-radius: 0; min-height: 0; background: transparent; background-image: none; border: none; box-shadow: none; color: @k_text; }
button.todo { padding: 0; min-height: 15px; border-radius: 4px; }
button.trow-button { padding: 0; min-height: 0; border-radius: 0; }
button.link { padding: 0; min-height: 0; background: transparent; border: none; box-shadow: none; color: @k_accent_text; font-size: 11px; }
button.link:hover { text-decoration: underline; }

/* segmented */
.segmented { background: @k_bg; border: 1px solid @k_border; border-radius: 4px; padding: 3px; }
.segmented button { min-height: 15px; padding: 6px 10px; border-radius: 4px; background: transparent; border: none; box-shadow: none; color: @k_muted; font-size: 12px; font-weight: 400; }
.segmented button:checked, .segmented button.on { background: @k_surface2; color: @k_text; font-weight: 600; }
.segmented button:disabled { color: @k_dim; }

/* filter row */
.filterbox { background: @k_field; border-radius: 4px; min-height: 26px; min-width: 180px; padding: 0 8px; }
.filterbox entry, .filterbox text { background: transparent; border: none; box-shadow: none; outline: none; min-height: 0; padding: 0; font-size: 11px; color: @k_text; }
.filterbox placeholder { color: @k_muted; }

/* table */
.thead { background: @k_sunken; min-height: 28px; padding: 0 12px; }
.thead label { font-size: 11px; font-weight: 500; color: @k_muted; }
.trow { min-height: 34px; padding: 0 12px; border-bottom: 1px solid @k_border; background: transparent; }
.trow:hover { background: alpha(@k_raised, 0.5); }
.trow.selected { background: @k_raised; }
.trow.tainted .tname { color: @k_text; }
list.plain, list.plain row { background: transparent; padding: 0; border: none; box-shadow: none; outline: none; color: @k_text; }
list.plain row:hover { background: alpha(@k_raised, 0.5); }
list.plain row:selected, list.plain row:selected:hover { background: @k_raised; color: @k_text; }
list.plain row:focus-visible { outline: 1px solid alpha(@k_accent, 0.6); outline-offset: -1px; }

/* compact list (detail and sessions) */
.litem { padding: 8px 12px; border-bottom: 1px solid @k_border; }
.litem:hover { background: alpha(@k_raised, 0.5); }
.litem.selected { background: @k_raised; }

/* call tree */
.tree-head { padding: 0; }
.tree-row { min-height: 40px; padding: 0 12px; border-top: 1px solid @k_border; }
.tree-row:hover { background: alpha(@k_raised, 0.5); }
.tree-row.selected { background: @k_raised; }
button.disclosure { min-width: 14px; min-height: 14px; padding: 0; background: transparent; border: none; box-shadow: none; color: @k_muted; }

/* content and kv */
.content-text { font-family: "JetBrains Mono", "DejaVu Sans Mono", monospace; font-size: 12px; color: @k_text2; }
.block-label { font-size: 11px; font-weight: 500; color: @k_muted; }
.kv-key { font-size: 12px; color: @k_muted; }
.kv-value { font-size: 12px; color: @k_text; }
.field { background: @k_field; border: 1px solid @k_border; border-radius: 4px; min-height: 38px; padding: 0 12px; }
.field label { font-family: "JetBrains Mono", "DejaVu Sans Mono", monospace; font-size: 13px; }
dropdown > button, .select > button { min-height: 34px; padding: 0 10px 0 12px; background: @k_field; border: 1px solid @k_border; border-radius: 4px; box-shadow: none; color: @k_text; font-size: 12px; }
dropdown, .select { font-family: "Inter", "Inter Variable", sans-serif; font-size: 12px; }
/* the popovers and their lists take GTK's own font unless named (the app's base: 13 px; the lists' rows 12 px) */
popover { font-family: "Inter", "Inter Variable", sans-serif; font-size: 13px; }
dropdown popover, .select popover { font-size: 12px; }
dropdown popover listview, .select popover listview { background: transparent; color: @k_text; }
dropdown popover listview > row, .select popover listview > row { min-height: 28px; padding: 0 10px; border-radius: 4px; background: transparent; color: @k_text; }
dropdown popover listview > row:hover, .select popover listview > row:hover { background: alpha(@k_raised, 0.5); }
dropdown popover listview > row:selected, .select popover listview > row:selected { background: @k_raised; color: @k_text; }
dropdown popover, .select popover, popover.menu { background: transparent; }
tooltip { background: @k_surface2; color: @k_text; border: 1px solid @k_border; border-radius: 4px; box-shadow: none; padding: 4px 8px; font-family: "Inter", "Inter Variable", sans-serif; font-size: 12px; font-weight: 400; }
popover > contents { background: @k_surface2; border: 1px solid @k_border; border-radius: 6px; box-shadow: none; padding: 6px; color: @k_text; }
popover > arrow { background: @k_surface2; border: 1px solid @k_border; }
popover modelbutton, popover button.menuitem { min-height: 30px; padding: 0 10px; border-radius: 4px; background: transparent; border: none; box-shadow: none; color: @k_text; font-size: 12px; }
popover button.menuitem:hover { background: @k_control; }
popover button.menuitem.on { background: @k_select; }
popover .menu-section { font-size: 11px; color: @k_muted; padding: 6px 10px 2px 10px; }

/* switch and slider */
switch { background: @k_control; border: none; border-radius: 99px; box-shadow: none; min-width: 40px; min-height: 22px; }
switch:checked { background: @k_accent; }
switch slider { background: @k_knob; border-radius: 99px; box-shadow: none; min-width: 18px; min-height: 18px; margin: 2px; border: 1px solid alpha(#000000, 0.08); }
scale { padding: 6px 0; }
scale trough { background: @k_control; border-radius: 3px; min-height: 6px; border: none; }
scale highlight { background: @k_accent; border-radius: 3px; border: none; margin: 0; min-height: 6px; }
scale slider { background: @k_knob; border-radius: 99px; min-width: 14px; min-height: 14px; margin: -5px; box-shadow: none; border: none; }

/* banners (avisos) */
.banner { background: @k_surface; border: 1px solid @k_border; border-radius: 6px; padding: 10px 12px; }
.banner.ok { border-color: @k_teal; }
.banner.warn { border-color: @k_gold; }
.banner.error { border-color: @k_coral; }
.banner.info { border-color: @k_blue; }
.banner.accent { border-color: @k_accent; }
.banner-icon { background: @k_surface2; border-radius: 6px; min-width: 32px; min-height: 32px; }
.banner-title { font-size: 13px; font-weight: 600; }
.banner-text { font-size: 12px; color: @k_text2; }
.cream-fg { color: @k_cream; }
.ok-fg { color: @k_teal; }
.warn-fg { color: @k_gold; }
.error-fg { color: @k_coral; }
.info-fg { color: @k_blue; }
.accent-fg { color: @k_accent_text; }
.muted-fg { color: @k_muted; }
.neutral-fg { color: @k_text2; }

/* skeleton, empty, toast, drawer */
.skeleton { background: @k_control; border-radius: 3px; }
.empty-title { font-size: 14px; font-weight: 600; }
.toast { background: @k_surface2; border: 1px solid @k_border; border-radius: 6px; padding: 8px 12px; }
.drawer { background: @k_surface; border-left: 1px solid @k_border; border-radius: 8px; }
.scrim { background: alpha(#0B0C10, 0.35); }
/* state pages (Estado: vazio / motor desligado / erro): sunken area, icon box, title, text, error detail */
.state-area { background: @k_sunken; border: 1px solid @k_border; border-radius: 6px; padding: 24px; }
.state-icon { background: @k_surface2; border-radius: 8px; min-width: 64px; min-height: 64px; }
.state-title { font-size: 20px; font-weight: 600;  }
.state-text { font-size: 13px; color: @k_text2; }
.error-detail { background: @k_base; border: none; border-radius: 4px; padding: 8px 10px; font-size: 11px; color: @k_muted; }
button.menuitem { padding: 6px 10px; border-radius: 4px; min-height: 28px; }
/* first use: step cards, vault choices, radio */
.fu-card { padding: 14px; }
.fu-step-title { font-size: 14px; }
.fu-title { font-size: 28px; font-weight: 600; }
window.narrow .fu-title { font-size: 20px; }
.fu-sub { font-size: 14px; color: @k_text2; }
window.narrow .fu-sub { font-size: 13px; }
.fu-promise { font-size: 10px; font-weight: 600; }
.step-badge { background: @k_accent; color: @k_accent_fg; border-radius: 99px; min-width: 22px; min-height: 22px; font-size: 11px; font-weight: 600; }
.choice { background: @k_surface2; border: none; border-radius: 6px; padding: 10px 12px; }
.choice:hover { background: @k_raised; }
.choice.on { border: 1px solid @k_accent; background: @k_raised; }
.choice.disabled { opacity: 0.5; }
/* forget: cascade rows, counts, progress */
.cascade-row { min-height: 34px; padding: 0 12px; }
.cascade-row.sep { border-top: 1px solid @k_border; }
.count-pill { background: @k_surface2; border: 1px solid @k_coral; border-radius: 4px; color: @k_coral; padding: 1px 6px; font-size: 11px; font-weight: 500; }
.num-pill { background: @k_surface2; border: 1px solid @k_border; border-radius: 4px; color: @k_text2; padding: 1px 6px; font-size: 11px; font-weight: 500; }
.kind-tile { background: @k_surface2; border-radius: 6px; min-width: 24px; min-height: 24px; padding: 2px; }
button.card.result-card { padding: 10px 12px; box-shadow: none; text-shadow: none; background-image: none; color: @k_text; }
button.arow { padding: 8px 10px; min-height: 0; border-radius: 6px; background: @k_bg; background-image: none; border: 1px solid @k_border; box-shadow: none; color: @k_text; }
button.arow:hover { background: @k_raised; }
button.card.result-card:hover { background: @k_raised; }
button.card.result-card.selected, .card.selected { border-color: @k_accent; background: @k_raised; }
button.card.result-card.tainted { border-color: @k_coral; }
.inspector-foot { padding: 12px; border-top: 1px solid @k_border; }
.chain-off { opacity: 0.55; }
.state-box { background: @k_bg; border: 1px solid @k_border; border-radius: 6px; padding: 10px 12px; }
.state-box.ok { border-color: @k_teal; }
.state-box.warn { border-color: @k_gold; }
.state-box.info { border-color: @k_blue; }
progressbar.meter trough { min-height: 6px; border-radius: 4px; background: @k_control; border: none; }
progressbar.meter progress { min-height: 6px; border-radius: 4px; background: @k_accent; border: none; }
progressbar.meter.ok progress { background: @k_teal; }
progressbar.meter.warn progress { background: @k_gold; }
progressbar.meter.info progress { background: @k_blue; }
progressbar trough { background: @k_control; border-radius: 99px; min-height: 4px; border: none; box-shadow: none; }
progressbar progress { background: @k_coral; border-radius: 99px; min-height: 4px; border: none; box-shadow: none; }
checkbutton.mindradio { padding: 0; min-width: 0; min-height: 0; }
checkbutton.mindradio radio { min-width: 14px; min-height: 14px; border-radius: 99px; border: 1px solid @k_border; background-color: @k_field; background-image: none; box-shadow: none; -gtk-icon-source: none; }
checkbutton.mindradio radio:checked { border-color: @k_accent; background-image: radial-gradient(@k_accent 40%, transparent 46%); }
flowboxchild { padding: 0; }
checkbutton check { min-width: 14px; min-height: 14px; margin: 0 6px 0 0; padding: 0; border-radius: 4px; border: 1px solid @k_divider; background-color: @k_field; background-image: none; box-shadow: none; color: transparent; -gtk-icon-size: 12px; }
checkbutton check:checked { background-color: @k_accent; border-color: @k_accent; color: @k_accent_fg; -gtk-icon-source: -gtk-icontheme("object-select-symbolic"); }
checkbutton check:disabled { opacity: 0.6; }
checkbutton.route-box check { margin: 0; }
scrolledwindow, viewport { background: transparent; }
scrolledwindow undershoot, scrolledwindow overshoot { background: none; }
scrollbar { background: transparent; border: none; }
scrollbar slider { background: alpha(@k_muted, 0.35); border-radius: 99px; min-width: 6px; min-height: 6px; border: none; }
textview, textview text { background: @k_field; color: @k_text2; }
"#;

/// The full stylesheet for a theme.
pub fn css(light: bool) -> String {
    format!("{}{}{}", if light { LIGHT } else { DARK }, if light { SELECT_LIGHT } else { SELECT_DARK }, RULES,)
}
