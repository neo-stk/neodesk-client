use crate::CodecFormat;
#[cfg(feature = "hwcodec")]
use hbb_common::anyhow::anyhow;
use hbb_common::{
    bail, chrono, log,
    message_proto::{message, video_frame, EncodedVideoFrame, Message},
    ResultType,
};
#[cfg(feature = "hwcodec")]
use hwcodec::mux::{MuxContext, Muxer};
use std::{
    fs::{File, OpenOptions},
    io,
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::mpsc::Sender,
    time::Instant,
};
use webm::mux::{self, Segment, Track, VideoTrack, Writer};

const MIN_SECS: u64 = 1;

// Replace characters that are invalid in Windows filename components so recordings remain portable.
// Control characters are also replaced because they can make filenames invalid
// on Windows or invisible and difficult to handle on Linux and macOS.
fn sanitize_filename_component(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// A new recording's file, and what is held open so its path stays the same
/// while it is written.
pub struct RecordFile {
    pub file: File,
    pub held: Vec<File>,
}

/// Makes a recording's file with this name in this folder, and the folder.
pub type OpenRecordFile = fn(&Path, &str) -> io::Result<RecordFile>;

#[derive(Debug, Clone)]
pub struct RecorderContext {
    pub server: bool,
    pub id: String,
    pub dir: String,
    pub display_idx: usize,
    pub camera: bool,
    pub tx: Option<Sender<RecordState>>,
    /// How the file is made, when not plainly by its path.
    pub open: Option<OpenRecordFile>,
}

impl RecorderContext {
    fn open(&self, filename: &str) -> io::Result<Option<RecordFile>> {
        let Some(open) = self.open else {
            return Ok(None);
        };
        let name = Path::new(filename).file_name().unwrap_or_default();
        open(Path::new(&self.dir), &name.to_string_lossy()).map(Some)
    }
}

#[derive(Debug, Clone)]
pub struct RecorderContext2 {
    pub filename: String,
    pub width: usize,
    pub height: usize,
    pub format: CodecFormat,
}

impl RecorderContext2 {
    pub fn set_filename(&mut self, ctx: &RecorderContext) -> ResultType<()> {
        if ctx.open.is_none() && !PathBuf::from(&ctx.dir).exists() {
            std::fs::create_dir_all(&ctx.dir)?;
        }
        let file = if ctx.server { "incoming" } else { "outgoing" }.to_string()
            + "_"
            + &sanitize_filename_component(&ctx.id)
            + &chrono::Local::now().format("_%Y%m%d%H%M%S%3f_").to_string()
            + &format!(
                "{}{}_",
                if ctx.camera { "camera" } else { "display" },
                ctx.display_idx
            )
            + &self.format.to_string().to_lowercase()
            + if self.format == CodecFormat::VP9
                || self.format == CodecFormat::VP8
                || self.format == CodecFormat::AV1
            {
                ".webm"
            } else {
                ".mp4"
            };
        self.filename = PathBuf::from(&ctx.dir)
            .join(file)
            .to_string_lossy()
            .to_string();
        Ok(())
    }
}

unsafe impl Send for Recorder {}
unsafe impl Sync for Recorder {}

pub trait RecorderApi {
    fn new(ctx: RecorderContext, ctx2: RecorderContext2) -> ResultType<Self>
    where
        Self: Sized;
    /// Write one encoded frame. `pts` is the (possibly rebased) timestamp to
    /// record, which can differ from `frame.pts` after a stream restart.
    fn write_video(&mut self, frame: &EncodedVideoFrame, pts: i64) -> bool;
}

#[derive(Debug)]
pub enum RecordState {
    NewFile(String),
    NewFrame,
    WriteTail,
    RemoveFile,
}

pub struct Recorder {
    pub inner: Option<Box<dyn RecorderApi>>,
    ctx: RecorderContext,
    ctx2: Option<RecorderContext2>,
    pts: Option<i64>,
    /// Added to every frame's pts before it is written, so the timestamps in
    /// the file keep rising even when the incoming stream restarts and its pts
    /// jumps back (e.g. a display refresh or the host's "switch to refresh").
    pts_offset: i64,
    /// The last timestamp actually written to the current file, used to pick a
    /// new [`Self::pts_offset`] on a backward jump.
    last_written_pts: Option<i64>,
    check_failed: bool,
}

impl Deref for Recorder {
    type Target = Option<Box<dyn RecorderApi>>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for Recorder {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl Recorder {
    pub fn new(ctx: RecorderContext) -> ResultType<Self> {
        Ok(Self {
            inner: None,
            ctx,
            ctx2: None,
            pts: None,
            pts_offset: 0,
            last_written_pts: None,
            check_failed: false,
        })
    }

    fn check(&mut self, w: usize, h: usize, format: CodecFormat) -> ResultType<()> {
        match self.ctx2 {
            Some(ref ctx2) => {
                if ctx2.width != w || ctx2.height != h || ctx2.format != format {
                    let mut ctx2 = RecorderContext2 {
                        width: w,
                        height: h,
                        format,
                        filename: Default::default(),
                    };
                    ctx2.set_filename(&self.ctx)?;
                    self.ctx2 = Some(ctx2);
                    self.inner = None;
                }
            }
            None => {
                let mut ctx2 = RecorderContext2 {
                    width: w,
                    height: h,
                    format,
                    filename: Default::default(),
                };
                ctx2.set_filename(&self.ctx)?;
                self.ctx2 = Some(ctx2);
                self.inner = None;
            }
        }
        let Some(ctx2) = &self.ctx2 else {
            bail!("ctx2 is None");
        };
        if self.inner.is_none() {
            self.inner = match format {
                CodecFormat::VP8 | CodecFormat::VP9 | CodecFormat::AV1 => Some(Box::new(
                    WebmRecorder::new(self.ctx.clone(), (*ctx2).clone())?,
                )),
                #[cfg(feature = "hwcodec")]
                _ => Some(Box::new(HwRecorder::new(
                    self.ctx.clone(),
                    (*ctx2).clone(),
                )?)),
                #[cfg(not(feature = "hwcodec"))]
                _ => bail!("unsupported codec type"),
            };
            // pts is None when new inner is created
            self.pts = None;
            // A new file starts a fresh timeline; drop any rebasing carried
            // over from the previous file.
            self.pts_offset = 0;
            self.last_written_pts = None;
            self.send_state(RecordState::NewFile(ctx2.filename.clone()));
        }
        Ok(())
    }

    pub fn write_message(&mut self, msg: &Message, w: usize, h: usize) {
        if let Some(message::Union::VideoFrame(vf)) = &msg.union {
            if let Some(frame) = &vf.union {
                self.write_frame(frame, w, h).ok();
            }
        }
    }

    pub fn directory(&self) -> &str {
        &self.ctx.dir
    }

    pub fn write_frame(
        &mut self,
        frame: &video_frame::Union,
        w: usize,
        h: usize,
    ) -> ResultType<()> {
        if self.check_failed {
            bail!("check failed");
        }
        let format = CodecFormat::from(frame);
        if format == CodecFormat::Unknown {
            bail!("unsupported frame type");
        }
        let res = self.check(w, h, format);
        if res.is_err() {
            self.check_failed = true;
            log::error!("check failed: {:?}", res);
            res?;
        }
        let frames = match frame {
            video_frame::Union::Vp8s(v)
            | video_frame::Union::Vp9s(v)
            | video_frame::Union::Av1s(v) => &v.frames,
            #[cfg(feature = "hwcodec")]
            video_frame::Union::H264s(v) | video_frame::Union::H265s(v) => &v.frames,
            _ => bail!("unsupported frame type"),
        };
        for f in frames.iter() {
            // Starting between key frames is normal. The muxer cannot use those frames.
            self.check_pts(f.pts);
            if self.pts.is_none() && !f.key {
                continue;
            }
            self.pts = Some(f.pts);
            let pts = f.pts + self.pts_offset;
            if !self.as_mut().is_some_and(|x| x.write_video(f, pts)) {
                bail!("failed to write video frame");
            }
            self.last_written_pts = Some(pts);
        }
        if self.pts.is_none() {
            return Ok(());
        }
        self.send_state(RecordState::NewFrame);
        Ok(())
    }

    // The muxer needs timestamps that keep rising within one file (a backward
    // pts makes an unplayable webm:
    // https://stackoverflow.com/questions/76379101/how-to-create-one-playable-webm-file-from-two-different-video-tracks-with-same-c).
    // When the incoming stream restarts and its pts jumps back (a display
    // refresh, or the host's "switch to refresh" when another display is added
    // on a reconnect), rebase: shift this and the following frames by a fixed
    // offset so the written timestamps stay monotonic in the same file, instead
    // of splitting off a stray short clip. A genuinely new stream (different
    // size or codec) is handled earlier in `check`, which starts a new file, so
    // by the time we get here the size and codec are unchanged.
    fn check_pts(&mut self, pts: i64) {
        let old_pts = self.pts;
        if old_pts.is_some_and(|old| old > pts) {
            // Continue one step past the last timestamp written to this file.
            self.pts_offset = self.last_written_pts.unwrap_or(0) + 1 - pts;
            log::info!(
                "pts {:?} -> {}, rebase by {} to keep one recording file",
                old_pts,
                pts,
                self.pts_offset
            );
            // Wait for the restarted stream's key frame before writing again.
            self.pts = None;
        }
    }

    fn send_state(&self, state: RecordState) {
        self.ctx.tx.as_ref().map(|tx| tx.send(state));
    }
}

struct WebmRecorder {
    vt: VideoTrack,
    webm: Option<Segment<Writer<File>>>,
    _held: Vec<File>,
    ctx: RecorderContext,
    ctx2: RecorderContext2,
    key: bool,
    written: bool,
    start: Instant,
}

impl RecorderApi for WebmRecorder {
    fn new(ctx: RecorderContext, ctx2: RecorderContext2) -> ResultType<Self> {
        let (out, held) = match ctx.open(&ctx2.filename)? {
            Some(RecordFile { file, held }) => (file, held),
            None => match {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&ctx2.filename)
            } {
                Ok(file) => (file, Vec::new()),
                Err(ref e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    (File::create(&ctx2.filename)?, Vec::new())
                }
                Err(e) => return Err(e.into()),
            },
        };
        let mut webm = match mux::Segment::new(mux::Writer::new(out)) {
            Some(v) => v,
            None => bail!("Failed to create webm mux"),
        };
        let vt = webm.add_video_track(
            ctx2.width as _,
            ctx2.height as _,
            None,
            if ctx2.format == CodecFormat::VP9 {
                mux::VideoCodecId::VP9
            } else if ctx2.format == CodecFormat::VP8 {
                mux::VideoCodecId::VP8
            } else {
                mux::VideoCodecId::AV1
            },
        );
        if ctx2.format == CodecFormat::AV1 {
            // [129, 8, 12, 0] in 3.6.0, but zero works
            let codec_private = vec![0, 0, 0, 0];
            if !webm.set_codec_private(vt.track_number(), &codec_private) {
                bail!("Failed to set codec private");
            }
        }
        Ok(WebmRecorder {
            vt,
            webm: Some(webm),
            _held: held,
            ctx,
            ctx2,
            key: false,
            written: false,
            start: Instant::now(),
        })
    }

    fn write_video(&mut self, frame: &EncodedVideoFrame, pts: i64) -> bool {
        if frame.key {
            self.key = true;
        }
        if self.key {
            let ok = self
                .vt
                .add_frame(&frame.data, pts as u64 * 1_000_000, frame.key);
            if ok {
                self.written = true;
            }
            ok
        } else {
            false
        }
    }
}

impl Drop for WebmRecorder {
    fn drop(&mut self) {
        let _ = std::mem::replace(&mut self.webm, None).map_or(false, |webm| webm.finalize(None));
        let mut state = RecordState::WriteTail;
        if !self.written || self.start.elapsed().as_secs() < MIN_SECS {
            std::fs::remove_file(&self.ctx2.filename).ok();
            state = RecordState::RemoveFile;
        }
        self.ctx.tx.as_ref().map(|tx| tx.send(state));
    }
}

#[cfg(feature = "hwcodec")]
struct HwRecorder {
    muxer: Option<Muxer>,
    /// The muxer opens the file once more, by its path
    file: Option<RecordFile>,
    ctx: RecorderContext,
    ctx2: RecorderContext2,
    written: bool,
    key: bool,
    start: Instant,
}

#[cfg(feature = "hwcodec")]
impl RecorderApi for HwRecorder {
    fn new(ctx: RecorderContext, ctx2: RecorderContext2) -> ResultType<Self> {
        let file = ctx.open(&ctx2.filename)?;
        let muxer = Muxer::new(MuxContext {
            filename: ctx2.filename.clone(),
            width: ctx2.width,
            height: ctx2.height,
            is265: ctx2.format == CodecFormat::H265,
            framerate: crate::hwcodec::DEFAULT_FPS as _,
        })
        .map_err(|_| anyhow!("Failed to create hardware muxer"))?;
        Ok(HwRecorder {
            muxer: Some(muxer),
            file,
            ctx,
            ctx2,
            written: false,
            key: false,
            start: Instant::now(),
        })
    }

    fn write_video(&mut self, frame: &EncodedVideoFrame, _pts: i64) -> bool {
        if frame.key {
            self.key = true;
        }
        if self.key {
            let ok = self
                .muxer
                .as_mut()
                .map(|m| m.write_video(&frame.data, frame.key).is_ok())
                .unwrap_or_default();
            if ok {
                self.written = true;
            }
            ok
        } else {
            false
        }
    }
}

#[cfg(feature = "hwcodec")]
impl Drop for HwRecorder {
    fn drop(&mut self) {
        self.muxer.as_mut().map(|m| m.write_tail().ok());
        let mut state = RecordState::WriteTail;
        if !self.written || self.start.elapsed().as_secs() < MIN_SECS {
            // The process cannot access the file because it is being used by another process
            self.muxer = None;
            // Its own handle too; the folders stay held until it is gone
            let _held = self.file.take().map(|file| file.held);
            std::fs::remove_file(&self.ctx2.filename).ok();
            state = RecordState::RemoveFile;
        }
        self.ctx.tx.as_ref().map(|tx| tx.send(state));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::message_proto::EncodedVideoFrames;

    fn vp9_key(pts: i64) -> video_frame::Union {
        video_frame::Union::Vp9s(EncodedVideoFrames {
            frames: vec![EncodedVideoFrame {
                key: true,
                pts,
                data: vec![1u8; 8].into(),
                ..Default::default()
            }]
            .into(),
            ..Default::default()
        })
    }

    fn vp9_ctx(dir: String, tx: Option<std::sync::mpsc::Sender<RecordState>>) -> RecorderContext {
        RecorderContext {
            server: false,
            id: String::new(),
            dir,
            display_idx: 0,
            camera: false,
            tx,
            open: None,
        }
    }

    /// A fake muxer that records the timestamp handed to each write.
    struct PtsCapture(std::sync::Arc<std::sync::Mutex<Vec<i64>>>);
    impl RecorderApi for PtsCapture {
        fn new(_: RecorderContext, _: RecorderContext2) -> ResultType<Self> {
            bail!("PtsCapture is constructed directly in tests");
        }
        fn write_video(&mut self, _: &EncodedVideoFrame, pts: i64) -> bool {
            self.0.lock().unwrap().push(pts);
            true
        }
    }

    #[test]
    fn a_backward_pts_rebases_into_one_file() {
        // The stream restarts and its pts jumps back (a display refresh or the
        // host's "switch to refresh"). The recording must stay in one file with
        // monotonic timestamps, not split off a stray short clip.
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<i64>::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut recorder = Recorder::new(vp9_ctx(String::new(), Some(tx))).unwrap();
        recorder.ctx2 = Some(RecorderContext2 {
            filename: String::new(),
            width: 640,
            height: 480,
            format: CodecFormat::VP9,
        });
        recorder.inner = Some(Box::new(PtsCapture(captured.clone())));
        for pts in [0i64, 10, 20] {
            recorder.write_frame(&vp9_key(pts), 640, 480).unwrap();
        }
        // Stream restart: pts jumps back to 0, same size and codec.
        recorder.write_frame(&vp9_key(0), 640, 480).unwrap();
        recorder.write_frame(&vp9_key(10), 640, 480).unwrap();
        let written = captured.lock().unwrap().clone();
        let new_files = rx
            .try_iter()
            .filter(|s| matches!(s, RecordState::NewFile(_)))
            .count();
        assert_eq!(new_files, 0, "rebase must not open a new file: {written:?}");
        assert_eq!(written.len(), 5, "every frame written: {written:?}");
        assert!(
            written.windows(2).all(|w| w[1] > w[0]),
            "timestamps must stay strictly increasing: {written:?}"
        );
    }

    #[test]
    fn a_size_change_starts_a_new_file() {
        // A genuinely new stream (different size) still opens a new file.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("nd-rec-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut recorder =
            Recorder::new(vp9_ctx(dir.to_string_lossy().to_string(), Some(tx))).unwrap();
        recorder.write_frame(&vp9_key(0), 640, 480).unwrap();
        recorder.write_frame(&vp9_key(10), 800, 600).unwrap();
        let new_files = rx
            .try_iter()
            .filter(|s| matches!(s, RecordState::NewFile(_)))
            .count();
        assert_eq!(new_files, 2, "each size opens its own file");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn waiting_for_a_key_frame_is_not_a_write_failure() {
        struct BrokenWriter;
        impl RecorderApi for BrokenWriter {
            fn new(_: RecorderContext, _: RecorderContext2) -> ResultType<Self> {
                Ok(Self)
            }
            fn write_video(&mut self, _: &EncodedVideoFrame, _: i64) -> bool {
                false
            }
        }
        let mut recorder = Recorder::new(RecorderContext {
            server: false,
            id: String::new(),
            dir: String::new(),
            display_idx: 0,
            camera: false,
            tx: None,
            open: None,
        })
        .unwrap();
        recorder.ctx2 = Some(RecorderContext2 {
            filename: String::new(),
            width: 640,
            height: 480,
            format: CodecFormat::VP9,
        });
        recorder.inner = Some(Box::new(BrokenWriter));
        let frame = |key| {
            video_frame::Union::Vp9s(EncodedVideoFrames {
                frames: vec![EncodedVideoFrame {
                    key,
                    ..Default::default()
                }]
                .into(),
                ..Default::default()
            })
        };
        assert!(recorder.write_frame(&frame(false), 640, 480).is_ok());
        assert!(recorder.write_frame(&frame(true), 640, 480).is_err());
    }

    #[test]
    fn sanitize_recording_filename_component() {
        assert_eq!(
            sanitize_filename_component("192.168.1.2:21118"),
            "192.168.1.2_21118"
        );
        assert_eq!(
            sanitize_filename_component("[2001:db8::1]:21118"),
            "[2001_db8__1]_21118"
        );
        assert_eq!(
            sanitize_filename_component("peer/name\\with?bad\nchars"),
            "peer_name_with_bad_chars"
        );
    }
}
