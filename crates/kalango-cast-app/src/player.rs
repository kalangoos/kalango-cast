//! The "After recording" page's player: a `GtkMediaStream` of Kalango Cast's own for GTK's video widget, over
//! [`cast_capture::viewer`]. GTK's (a `GtkMediaFile`) starts GStreamer, opens the file and sets its GL up on the GTK
//! thread: the window froze for 0,6 s (a fast computer, all of it in memory) to 6 s on the first recording shown.

use std::path::Path;
use std::time::Duration;

use cast_capture::viewer::{Ask, Said, Viewer};
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, gio, glib};

mod imp {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    pub struct Recording {
        pub viewer: RefCell<Option<Viewer>>,
        pub picture: RefCell<Option<gdk::Texture>>,
    }

    impl Recording {
        fn ask(&self, ask: Ask) {
            if let Some(v) = self.viewer.borrow().as_ref() {
                v.ask(ask);
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Recording {
        const NAME: &'static str = "KalangoCastRecording";
        type Type = super::Recording;
        type ParentType = gtk::MediaStream;
        type Interfaces = (gdk::Paintable,);
    }

    impl ObjectImpl for Recording {}

    impl MediaStreamImpl for Recording {
        fn play(&self) -> bool {
            // at its end: from the start again
            if self.obj().is_ended() {
                self.ask(Ask::Seek(Duration::ZERO));
            }
            self.ask(Ask::Play);
            true
        }

        fn pause(&self) {
            self.ask(Ask::Pause);
        }

        fn seek(&self, timestamp: i64) {
            self.ask(Ask::Seek(Duration::from_micros(timestamp.max(0) as u64)));
        }

        fn update_audio(&self, muted: bool, volume: f64) {
            self.ask(Ask::Sound { muted, volume });
        }

        // (nothing here draws on a surface of its own)
        fn realize(&self, _surface: gdk::Surface) {}
        fn unrealize(&self, _surface: gdk::Surface) {}
    }

    impl PaintableImpl for Recording {
        fn intrinsic_width(&self) -> i32 {
            self.picture.borrow().as_ref().map_or(0, |t| t.width())
        }

        fn intrinsic_height(&self) -> i32 {
            self.picture.borrow().as_ref().map_or(0, |t| t.height())
        }

        fn snapshot(&self, snapshot: &gdk::Snapshot, width: f64, height: f64) {
            if let Some(t) = self.picture.borrow().as_ref() {
                t.snapshot(snapshot, width, height);
            }
        }
    }
}

glib::wrapper! {
    /// A recording in the player.
    pub struct Recording(ObjectSubclass<imp::Recording>) @extends gtk::MediaStream, @implements gdk::Paintable;
}

impl Recording {
    /// `path`, opened on another thread: ready when its first picture is there.
    pub fn open(path: &Path) -> Recording {
        let s: Recording = glib::Object::new();
        let (tx, rx) = async_channel::unbounded();
        let viewer = Viewer::open(path, move |said| {
            let _ = tx.try_send(said);
        });
        *s.imp().viewer.borrow_mut() = Some(viewer);
        let weak = s.downgrade();
        glib::spawn_future_local(async move {
            while let Ok(said) = rx.recv().await {
                let Some(s) = weak.upgrade() else { return };
                s.heard(said);
            }
        });
        s
    }

    fn heard(&self, said: Said) {
        let us = |d: Duration| d.as_micros().min(i64::MAX as u128) as i64;
        match said {
            Said::Ready { audio, video, duration } => self.stream_prepared(audio, video, true, us(duration)),
            Said::Picture => {
                let Some(p) = self.imp().viewer.borrow().as_ref().and_then(Viewer::picture) else { return };
                let (w, h) = (p.width as i32, p.height as i32);
                let stride = p.width as usize * 4;
                let t = gdk::MemoryTexture::new(w, h, gdk::MemoryFormat::B8g8r8x8, &glib::Bytes::from_owned(p), stride);
                let old = self.imp().picture.replace(Some(t.upcast()));
                if old.is_none_or(|o| (o.width(), o.height()) != (w, h)) {
                    self.invalidate_size();
                }
                self.invalidate_contents();
            }
            Said::At(t) => self.update(us(t)),
            Said::Sought if self.is_seeking() => self.seek_success(),
            Said::Sought => {}
            Said::Ended => self.stream_ended(),
            Said::Failed(why) => {
                crate::say!("{why}");
                self.set_error(glib::Error::new(gio::IOErrorEnum::Failed, &why));
            }
        }
    }
}
