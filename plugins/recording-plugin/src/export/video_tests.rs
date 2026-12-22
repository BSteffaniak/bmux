use super::*;
use crate::export::benchmark::{benchmark_track, write_recording};
use crate::export::export_recording;
use bmux_recording_plugin_api::RecordingExportFormat;
use switchy_uuid::Uuid;

/// A directory removed at the end.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("bmux-video-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn files(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(&self.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn names(settings: &RecordingExportSettings, container: Container) -> Vec<&'static str> {
    candidates(settings, container)
        .into_iter()
        .map(|encoder| encoder.name)
        .collect()
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(ToString::to_string).collect()
}

#[test]
fn encoders_are_chosen_ordered_and_excluded_by_name_or_group() {
    let default = RecordingExportSettings::default();
    assert_eq!(
        names(&default, Container::Mp4),
        [
            "av1_nvenc",
            "hevc_nvenc",
            "h264_nvenc",
            "av1_vaapi",
            "hevc_vaapi",
            "h264_vaapi",
            "hevc_videotoolbox",
            "h264_videotoolbox",
            "libsvtav1",
            "libx264"
        ]
    );
    assert_eq!(
        names(&default, Container::WebM),
        [
            "av1_nvenc",
            "av1_vaapi",
            "vp9_vaapi",
            "libsvtav1",
            "libvpx-vp9"
        ]
    );
    let software = RecordingExportSettings {
        video_encoders_exclude: strings(&["hardware"]),
        ..RecordingExportSettings::default()
    };
    assert_eq!(names(&software, Container::Mp4), ["libsvtav1", "libx264"]);
    let ordered = RecordingExportSettings {
        video_encoders: strings(&["libx264", "VAAPI", "mystery", "libx264"]),
        video_encoders_exclude: strings(&["av1_vaapi"]),
        ..RecordingExportSettings::default()
    };
    assert_eq!(
        names(&ordered, Container::Mp4),
        ["libx264", "hevc_vaapi", "h264_vaapi"]
    );
    let nothing = RecordingExportSettings {
        video_encoders_exclude: strings(&["hardware", "software"]),
        ..RecordingExportSettings::default()
    };
    let shape = Shape {
        width: 16,
        height: 16,
        fps: 10,
    };
    let refusal = select(&nothing, Container::Mp4, shape, Path::new("out.mp4")).unwrap_err();
    assert!(refusal.to_string().contains("allows no mp4 encoder"));
}

/// Stand-ins for ffmpeg, so its failures can be staged.
#[cfg(unix)]
mod staged {
    use super::*;

    const LIST: &str = r#"case "$*" in *-encoders*) echo " V..... libx264 H.264"; exit 0;; esac
for output; do :; done
"#;

    /// An executable script; written by a child, so no writable descriptor of
    /// this process keeps it from running.
    fn script(scratch: &Scratch, body: &str) -> PathBuf {
        let path = scratch.0.join("ffmpeg");
        let mut child = Command::new("sh")
            .args(["-c", r#"cat > "$1" && chmod +x "$1""#, "sh"])
            .arg(&path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        write!(input, "#!/bin/sh\n{LIST}{body}").unwrap();
        drop(input);
        assert!(child.wait().unwrap().success());
        path
    }

    fn recipe(program: PathBuf) -> Recipe {
        let settings = RecordingExportSettings {
            ffmpeg: Some(program),
            ..RecordingExportSettings::default()
        };
        let x264 = ENCODERS.into_iter().find(|one| one.name == "libx264");
        let shape = Shape {
            width: 64,
            height: 64,
            fps: 10,
        };
        Recipe::new(&settings, x264.unwrap(), None, Container::Mp4, shape)
    }

    const FRAME: [u8; 64 * 64 * 4] = [7; 64 * 64 * 4];

    #[test]
    fn frames_repeat_until_the_next_and_the_file_appears_once_complete() {
        let scratch = Scratch::new();
        let recipe = recipe(script(&scratch, r#"cat > "$output""#));
        let output = scratch.0.join("out.mp4");
        std::fs::write(&output, "an earlier export").unwrap();
        let mut video = VideoEncoder::new(&recipe, &output).unwrap();
        video.show(&FRAME, 0).unwrap();
        video.show(&FRAME, 1).unwrap();
        video.show(&FRAME, 40).unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), b"an earlier export");
        video.finish(50).unwrap();
        assert_eq!(std::fs::read(&output).unwrap().len(), FRAME.len() * 50);
        assert_eq!(scratch.files(), ["ffmpeg", "out.mp4"]);
    }

    #[test]
    fn an_encoder_dying_midway_is_reported_and_leaves_no_file() {
        let scratch = Scratch::new();
        let recipe = recipe(script(
            &scratch,
            r#"head -c 40000 > "$output"; echo "the GPU fell off the bus" >&2; exit 3"#,
        ));
        let output = scratch.0.join("out.mp4");
        let mut video = VideoEncoder::new(&recipe, &output).unwrap();
        let error = (0..100)
            .find_map(|at| video.show(&FRAME, at).err())
            .expect("the encoder stopped");
        drop(video);
        let error = format!("{error:#}");
        assert!(error.contains("the GPU fell off the bus"), "{error}");
        assert!(error.contains("libx264"), "{error}");
        assert_eq!(scratch.files(), ["ffmpeg"]);
    }

    #[test]
    fn an_encoder_failing_at_the_end_is_reported_and_leaves_no_file() {
        let scratch = Scratch::new();
        let recipe = recipe(script(
            &scratch,
            r#"cat > "$output"; echo "disk full" >&2; exit 1"#,
        ));
        let output = scratch.0.join("out.mp4");
        let mut video = VideoEncoder::new(&recipe, &output).unwrap();
        video.show(&FRAME, 0).unwrap();
        let error = format!("{:#}", video.finish(3).unwrap_err());
        assert!(error.contains("disk full"), "{error}");
        assert_eq!(scratch.files(), ["ffmpeg"]);
    }

    #[test]
    fn a_hung_encoder_is_refused_within_the_timeout() {
        for hang in ["exec sleep 600", "cat > /dev/null; exec sleep 600"] {
            let scratch = Scratch::new();
            let recipe = recipe(script(&scratch, hang));
            let started = Instant::now();
            let output = scratch.0.join("out.mp4");
            let error = trial(&recipe, &output, Duration::from_millis(300)).unwrap_err();
            assert!(started.elapsed() < Duration::from_secs(30), "{error:#}");
            assert_eq!(scratch.files(), ["ffmpeg"]);
        }
    }

    #[test]
    fn cancelling_ends_the_encoder_and_leaves_no_file() {
        let scratch = Scratch::new();
        let recipe = recipe(script(
            &scratch,
            r#"echo $$ > "$output.pid"; exec cat > "$output""#,
        ));
        let mut video = VideoEncoder::new(&recipe, &scratch.0.join("out.mp4")).unwrap();
        video.show(&FRAME, 0).unwrap();
        video.show(&FRAME, 5).unwrap();
        drop(video);
        let left: Vec<_> = scratch
            .files()
            .into_iter()
            .filter(|name| !name.contains(".pid") && name != "ffmpeg")
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn without_a_working_encoder_a_gif_is_written_and_named_so() {
        let scratch = Scratch::new();
        // Lists libx264, which then refuses to open.
        let program = script(&scratch, "exit 1");
        let recording = scratch.0.join("recording");
        write_recording(&recording, &benchmark_track(1));
        let settings = RecordingExportSettings {
            format: RecordingExportFormat::Mp4,
            ffmpeg: Some(program),
            ..RecordingExportSettings::default()
        };
        let output = scratch.0.join("out.mp4");
        let written = export_recording(
            &recording,
            Uuid::nil(),
            output.to_str().unwrap(),
            5,
            25,
            &settings,
        )
        .unwrap();
        assert_eq!(written, scratch.0.join("out.gif"));
        assert!(std::fs::read(&written).unwrap().starts_with(b"GIF89a"));
        assert_eq!(scratch.files(), ["ffmpeg", "out.gif", "recording"]);
    }
}

/// What a video file holds, as ffprobe counts it.
#[derive(Debug)]
struct Probed {
    codec: String,
    width: u32,
    height: u32,
    frames: u64,
    seconds: f64,
}

fn probe(path: &Path) -> Probed {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-count_frames", "-select_streams", "v:0"])
        .args([
            "-show_entries",
            "stream=codec_name,width,height,nb_read_frames:format=duration",
        ])
        .args(["-of", "default=noprint_wrappers=1"])
        .arg(path)
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let value = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            .filter(|value| *value != "N/A")
            .unwrap_or_else(|| panic!("no {key} in {}: {text}", path.display()))
            .to_string()
    };
    Probed {
        codec: value("codec_name"),
        width: value("width").parse().unwrap(),
        height: value("height").parse().unwrap(),
        frames: value("nb_read_frames").parse().unwrap(),
        seconds: value("duration").parse().unwrap(),
    }
}

/// With ffmpeg on `PATH`, every encoder that works here exports the whole
/// recording at the right size. NVENC is left out: opening a faulted GPU can
/// hang the machine's driver. `BMUX_TEST_NVENC=1` includes it.
#[test]
fn working_encoders_export_every_sample_at_the_right_size() {
    let mut settings = RecordingExportSettings {
        video_encoders_exclude: strings(&["nvenc"]),
        ..RecordingExportSettings::default()
    };
    if std::env::var("BMUX_TEST_NVENC").is_ok_and(|value| value == "1") {
        settings.video_encoders_exclude.clear();
    }
    let Ok(listed) = listed_encoders(&program(&settings)) else {
        eprintln!("skipped: no ffmpeg on PATH");
        return;
    };
    let scratch = Scratch::new();
    let recording = scratch.0.join("recording");
    write_recording(&recording, &benchmark_track(2));
    let mut worked = Vec::new();
    for (container, format) in [
        (Container::Mp4, RecordingExportFormat::Mp4),
        (Container::WebM, RecordingExportFormat::Webm),
    ] {
        for encoder in candidates(&settings, container) {
            for video_quality in [
                RecordingVideoQuality::Sharp,
                RecordingVideoQuality::Compatible,
            ] {
                let one = RecordingExportSettings {
                    format,
                    video_encoders: vec![encoder.name.to_string()],
                    video_quality,
                    ..settings.clone()
                };
                let output = scratch.0.join(format!("out.{}", container.extension()));
                eprintln!("{} {video_quality:?}", encoder.name);
                let written = export_recording(
                    &recording,
                    Uuid::nil(),
                    output.to_str().unwrap(),
                    10,
                    // Odd sizes: 2.55 x 5.1 pixel cells become 3 x 5.
                    30,
                    &one,
                )
                .unwrap();
                if written != output {
                    assert!(
                        encoder.family != Family::Software
                            || !listed.iter().any(|name| name == encoder.name),
                        "{} is in this ffmpeg but did not work",
                        encoder.name
                    );
                    continue;
                }
                let probed = probe(&written);
                let what = format!("{} {video_quality:?}: {probed:?}", encoder.name);
                // Two seconds of ten samples; the last covers the end.
                assert_eq!(probed.frames, 20, "{what}");
                assert!((probed.seconds - 2.0).abs() < 0.11, "{what}");
                assert!(probed.width.abs_diff(160 * 3) <= 1, "{what}");
                assert!(probed.height.abs_diff(45 * 5) <= 1, "{what}");
                let codec = ["av1", "hevc", "h264", "vp9"]
                    .into_iter()
                    .find(|codec| encoder.name.replace("x264", "h264").contains(codec));
                assert_eq!(codec, Some(probed.codec.as_str()), "{what}");
                eprintln!("{what}");
                worked.push(encoder.name);
                std::fs::remove_file(&written).unwrap();
            }
        }
    }
    eprintln!("worked: {worked:?}");
}
