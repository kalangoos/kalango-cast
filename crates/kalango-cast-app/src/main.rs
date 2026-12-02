//! Kalango Cast's app: the studio window of the recording engine (`kalango-castd`).

mod add_source;
mod after_recording;
mod app;
mod audio;
mod broadcast;
mod caption_layer;
mod captions;
mod client;
mod control;
mod daemon;
mod director;
mod first_use;
mod groups;
mod iso;
mod layer_images;
mod levels;
mod model;
mod motion;
mod obsws;
mod performance;
mod planned;
mod recovery;
mod scene_editor;
mod scenes;
mod studio;
mod style;
mod ui;
mod voice;

fn main() -> gtk::glib::ExitCode {
    // other programs of the same user must not be able to read this process (the consent secret lives in its memory)
    // SAFETY: prctl with PR_SET_DUMPABLE and a plain integer argument.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    app::run()
}
