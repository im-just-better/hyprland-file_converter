//! Upscaling video: one ffmpeg decodes, the network enlarges the frames, another
//! ffmpeg encodes them and copies the sound and subtitles from the source.
//! Nothing goes through a file, and the queues are short, so the memory stays
//! flat however long the video is.

use crate::convert::{extension_of, ffmpeg, ffmpeg_error};
use crate::job::{Job, Running};
use crate::upscale::{Frame, Hooks, Rect, Sample, Scale, Upscaler, changed_rect, paste};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};

/// The longest side that the result may have.
const MAX_SIDE: u64 = 8192;
/// Frames that wait between two steps. More would only use memory.
const QUEUE: usize = 3;
/// Above this long side the picture is encoded as HEVC, which H.264 cannot do.
const MAX_H264_SIDE: usize = 4096;
/// NVIDIA's encoders refuse smaller results (H.264 below 145 x 49 on an RTX 3060).
const SMALLEST_FOR_CARD: (usize, usize) = (160, 64);
/// Rates that cameras and screens use, for when the file does not say.
const COMMON_RATES: [u32; 6] = [24, 25, 30, 50, 60, 120];

/// A video as the program needs to know it.
#[derive(Debug, Clone, Default)]
pub struct VideoInfo {
    /// As shown, after the rotation that phones store as metadata.
    pub width: u32,
    pub height: u32,
    /// Bits of a sample of the picture.
    bits: u32,
    matrix: Option<String>,
    primaries: Option<String>,
    transfer: Option<String>,
    sar: Option<(u32, u32)>,
    /// What ffmpeg takes as a rate: `25` or `30000/1001`.
    rate: String,
    fps: f64,
    duration: Option<f64>,
    video_start: f64,
    format_start: f64,
    interlaced: bool,
    /// `master-display` and `max-cll` of HDR10 for x265.
    hdr: Vec<String>,
    extras: Vec<Extra>,
}

#[derive(Debug, Clone, PartialEq)]
struct Extra {
    index: u64,
    kind: Kind,
    codec: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Audio,
    Subtitle,
    Attachment,
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

/// `30000/1001` or `1:1` as numbers. `None` for zero denominators.
fn ratio(text: &str) -> Option<(u32, u32)> {
    let (top, bottom) = text.split_once(['/', ':'])?;
    let (top, bottom) = (top.trim().parse().ok()?, bottom.trim().parse().ok()?);
    (bottom != 0).then_some((top, bottom))
}

/// What a color property says, `None` when it does not know.
fn known(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    (!matches!(text, "" | "unknown" | "unspecified" | "reserved" | "N/A")).then(|| text.into())
}

/// The first picture that is not cover art, and the sound and subtitles.
pub fn probe(input: &Path) -> Result<VideoInfo> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(input)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| match err.kind() {
            ErrorKind::NotFound => anyhow!("ffmpeg is not installed."),
            _ => anyhow!("Could not run ffprobe: {err}"),
        })?;
    if !output.status.success() {
        let errors = String::from_utf8_lossy(&output.stderr);
        bail!("{}", ffmpeg_error(&errors).replace("ffmpeg:", "ffprobe:"));
    }
    let mut info = parse_info(&output.stdout)?;
    // Looking into the frames is slower, and only HDR has the numbers.
    if info.hdr.is_empty() && info.transfer.as_deref() == Some("smpte2084") {
        info.hdr = frame_hdr(input);
    }
    Ok(info)
}

fn parse_info(json: &[u8]) -> Result<VideoInfo> {
    let json: Value = serde_json::from_slice(json).context("Could not read the video")?;
    let streams = json["streams"].as_array().cloned().unwrap_or_default();
    let video = streams
        .iter()
        .find(|stream| {
            stream["codec_type"] == "video" && stream["disposition"]["attached_pic"] != 1
        })
        .ok_or_else(|| anyhow!("The video has no picture."))?;

    let (coded_width, coded_height) = (
        number(&video["width"]).unwrap_or(0.0) as u32,
        number(&video["height"]).unwrap_or(0.0) as u32,
    );
    if coded_width == 0 || coded_height == 0 {
        bail!("The video has no picture.");
    }
    // The display matrix of the stream, or the old tag of phones.
    let rotation = video["side_data_list"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|data| number(&data["rotation"]))
        .or_else(|| number(&video["tags"]["rotate"]))
        .unwrap_or(0.0);
    let turned = (rotation.rem_euclid(180.0) - 90.0).abs() < 1.0;
    let (width, height) = if turned {
        (coded_height, coded_width)
    } else {
        (coded_width, coded_height)
    };
    // The aspect of the pixels turns with the picture.
    let sar = video["sample_aspect_ratio"]
        .as_str()
        .and_then(ratio)
        .filter(|(top, _)| *top != 0)
        .map(|(top, bottom)| if turned { (bottom, top) } else { (top, bottom) });

    let pixel_format = video["pix_fmt"].as_str().unwrap_or("yuv420p");
    let bits = number(&video["bits_per_raw_sample"])
        .map(|bits| bits as u32)
        .filter(|bits| *bits > 0)
        .unwrap_or_else(|| {
            let high = [
                "10le", "10be", "12le", "12be", "p10", "p12", "p16", "16le", "p14",
            ];
            if high.iter().any(|mark| pixel_format.contains(mark)) {
                10
            } else {
                8
            }
        });

    let rate_of = |key: &str| video[key].as_str().and_then(ratio);
    let (declared, average) = (rate_of("r_frame_rate"), rate_of("avg_frame_rate"));
    let (rate, fps) = choose_rate(declared, average);

    let format = &json["format"];
    let extras = streams
        .iter()
        .filter_map(|stream| {
            let kind = match stream["codec_type"].as_str()? {
                "audio" => Kind::Audio,
                "subtitle" => Kind::Subtitle,
                "attachment" => Kind::Attachment,
                _ => return None,
            };
            Some(Extra {
                index: number(&stream["index"])? as u64,
                kind,
                codec: stream["codec_name"].as_str().unwrap_or("").into(),
            })
        })
        .collect();

    Ok(VideoInfo {
        width,
        height,
        bits,
        matrix: known(&video["color_space"]),
        primaries: known(&video["color_primaries"]),
        transfer: known(&video["color_transfer"]),
        sar,
        rate,
        fps,
        duration: number(&video["duration"])
            .or_else(|| number(&format["duration"]))
            .filter(|seconds| *seconds > 0.0),
        video_start: number(&video["start_time"]).unwrap_or(0.0),
        format_start: number(&format["start_time"]).unwrap_or(0.0),
        interlaced: matches!(
            video["field_order"].as_str(),
            Some("tt" | "bb" | "tb" | "bt")
        ),
        hdr: hdr_parameters(video),
        extras,
    })
}

/// The HDR10 numbers of the first frame, for files that keep them in the
/// stream instead of the container.
fn frame_hdr(input: &Path) -> Vec<String> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-read_intervals",
            "%+#1",
        ])
        .args(["-show_frames", "-of", "json"])
        .arg(input)
        .stdin(Stdio::null())
        .output();
    let json: Value = output
        .ok()
        .and_then(|output| serde_json::from_slice(&output.stdout).ok())
        .unwrap_or_default();
    json["frames"]
        .get(0)
        .map(hdr_parameters)
        .unwrap_or_default()
}

/// The rate the frames are made at. The declared one when it is about right,
/// else the next common one: a rate that was guessed from variable timestamps
/// can be anything, and a few repeated frames cost nothing.
fn choose_rate(declared: Option<(u32, u32)>, average: Option<(u32, u32)>) -> (String, f64) {
    let value = |(top, bottom): (u32, u32)| f64::from(top) / f64::from(bottom);
    let text = |(top, bottom): (u32, u32)| {
        if bottom == 1 {
            top.to_string()
        } else {
            format!("{top}/{bottom}")
        }
    };
    let (Some(declared), average) = (declared.filter(|rate| rate.0 > 0), average) else {
        return average
            .filter(|rate| rate.0 > 0)
            .map_or(("25".into(), 25.0), |rate| (text(rate), value(rate)));
    };
    let Some(average) = average.filter(|rate| rate.0 > 0) else {
        return (text(declared), value(declared));
    };
    let (declared_fps, average_fps) = (value(declared), value(average));
    // Up to 60 it is a rate that the frames can really come at: a screen
    // recording with still stretches has a low average, and would lose frames.
    if declared_fps >= average_fps && (declared_fps <= 60.0 || declared_fps <= average_fps * 1.5) {
        return (text(declared), declared_fps);
    }
    match COMMON_RATES
        .iter()
        .find(|rate| f64::from(**rate) >= average_fps - 0.01)
    {
        Some(rate) => (rate.to_string(), f64::from(*rate)),
        None => (text(average), average_fps),
    }
}

/// HDR10 for x265, when the numbers are in the units that it takes.
fn hdr_parameters(video: &Value) -> Vec<String> {
    let mut parameters = Vec::new();
    for data in video["side_data_list"].as_array().into_iter().flatten() {
        let part = |key: &str, unit: u32| {
            let (top, bottom) = ratio(data[key].as_str()?)?;
            (bottom == unit).then_some(top)
        };
        match data["side_data_type"].as_str() {
            Some("Mastering display metadata") => {
                let found = (|| {
                    Some(format!(
                        "master-display=G({},{})B({},{})R({},{})WP({},{})L({},{})",
                        part("green_x", 50000)?,
                        part("green_y", 50000)?,
                        part("blue_x", 50000)?,
                        part("blue_y", 50000)?,
                        part("red_x", 50000)?,
                        part("red_y", 50000)?,
                        part("white_point_x", 50000)?,
                        part("white_point_y", 50000)?,
                        part("max_luminance", 10000)?,
                        part("min_luminance", 10000)?,
                    ))
                })();
                parameters.extend(found);
            }
            Some("Content light level metadata") => {
                if let (Some(max), Some(average)) =
                    (number(&data["max_content"]), number(&data["max_average"]))
                {
                    parameters.push(format!("max-cll={},{}", max as u32, average as u32));
                }
            }
            _ => {}
        }
    }
    parameters
}

/// Refuses results that are larger than 8K, from the size of the picture.
pub fn check_dimensions((width, height): (u32, u32), scale: Scale) -> Result<()> {
    if u64::from(width.max(height)) * scale.factor() as u64 > MAX_SIDE {
        bail!("The result would be larger than 8K.");
    }
    Ok(())
}

/// The container of the result: Matroska stays, the rest becomes MP4, which
/// plays everywhere.
pub fn container_extension(input: &Path) -> &'static str {
    match extension_of(input).as_str() {
        "mkv" | "webm" => "mkv",
        _ => "mp4",
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Container {
    Mp4,
    Matroska,
}

impl Container {
    /// The name of the format for ffmpeg's `-f`.
    fn format(self) -> &'static str {
        match self {
            Container::Mp4 => "mp4",
            Container::Matroska => "matroska",
        }
    }
}

// ---------------------------------------------------------------------------
// Sound, subtitles and what else comes along
// ---------------------------------------------------------------------------

/// How much of the sound and the extras is given up. The first level that the
/// container takes is used, and that is found out before any picture is made.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Level {
    /// Everything, with the sound copied where the container can hold it.
    Copy,
    /// The sound is encoded again.
    EncodeSound,
    /// No subtitles and no attachments.
    SoundOnly,
}

fn audio_fits(container: Container, codec: &str) -> bool {
    match container {
        Container::Matroska => true,
        Container::Mp4 => matches!(codec, "aac" | "mp3" | "ac3" | "eac3" | "alac" | "opus"),
    }
}

/// Subtitles that are text can go into MP4; pictures cannot.
fn text_subtitles(codec: &str) -> bool {
    matches!(
        codec,
        "subrip" | "srt" | "ass" | "ssa" | "mov_text" | "webvtt" | "text"
    )
}

/// The `-map` and codec options for the sound and extras of the source, which is
/// input number `input`.
fn extra_arguments(
    info: &VideoInfo,
    container: Container,
    level: Level,
    input: usize,
) -> Vec<String> {
    let mut arguments = Vec::new();
    let (mut audio, mut subtitles) = (0, 0);
    for extra in &info.extras {
        let map = |arguments: &mut Vec<String>| {
            arguments.extend(["-map".into(), format!("{input}:{}", extra.index)]);
        };
        match extra.kind {
            Kind::Audio => {
                map(&mut arguments);
                let copy = level == Level::Copy && audio_fits(container, &extra.codec);
                if copy {
                    arguments.extend([format!("-c:a:{audio}"), "copy".into()]);
                } else {
                    arguments.extend([
                        format!("-c:a:{audio}"),
                        "aac".into(),
                        format!("-b:a:{audio}"),
                        "192k".into(),
                    ]);
                }
                audio += 1;
            }
            Kind::Subtitle if level != Level::SoundOnly => {
                if container == Container::Mp4 && !text_subtitles(&extra.codec) {
                    continue;
                }
                map(&mut arguments);
                let codec = if container == Container::Mp4 {
                    "mov_text"
                } else {
                    "copy"
                };
                arguments.extend([format!("-c:s:{subtitles}"), codec.into()]);
                subtitles += 1;
            }
            Kind::Attachment if level != Level::SoundOnly && container == Container::Matroska => {
                map(&mut arguments);
                arguments.extend(["-c:t".into(), "copy".into()]);
            }
            _ => {}
        }
    }
    arguments
}

/// Finds the level that ffmpeg can write, by writing one second of the sound and
/// the extras to nowhere. Failing after hours of work is not acceptable.
fn choose_level(input: &Path, info: &VideoInfo, container: Container) -> Result<Level> {
    for level in [Level::Copy, Level::EncodeSound, Level::SoundOnly] {
        let arguments = extra_arguments(info, container, level, 0);
        if arguments.is_empty() {
            return Ok(level);
        }
        let works = Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(input)
            .args(&arguments)
            .args(["-t", "1", "-f", container.format(), "-y", "/dev/null"])
            .stdin(Stdio::null())
            .output()
            .map_err(|err| match err.kind() {
                ErrorKind::NotFound => anyhow!("ffmpeg is not installed."),
                _ => anyhow!("Could not run ffmpeg: {err}"),
            })?
            .status
            .success();
        if works {
            return Ok(level);
        }
    }
    bail!("The sound of the video cannot be written.");
}

// ---------------------------------------------------------------------------
// The two ffmpeg commands
// ---------------------------------------------------------------------------

/// The matrix that swscale should read the YUV with. A video that does not say
/// is guessed from its size, as players do: swscale would guess BT.601 and shift
/// the colors of every HD video.
fn input_matrix(info: &VideoInfo) -> &'static str {
    match info.matrix.as_deref() {
        Some("bt709") => "bt709",
        Some("smpte170m") => "smpte170m",
        Some("bt470bg") => "bt470",
        Some("smpte240m") => "smpte240m",
        Some("fcc") => "fcc",
        Some("bt2020nc" | "bt2020c") => "bt2020",
        _ if info.width >= 1280 || info.height > 576 => "bt709",
        _ => "bt601",
    }
}

fn is_bt2020(info: &VideoInfo) -> bool {
    info.matrix
        .as_deref()
        .is_some_and(|matrix| matrix.starts_with("bt2020"))
        || info.primaries.as_deref() == Some("bt2020")
}

/// Decodes the first picture stream to PPM files in a pipe, rotated, with
/// the colors converted to RGB with the right matrix, and at a steady rate.
fn decoder_command(input: &Path, info: &VideoInfo) -> Command {
    // A fixed shift, not `PTS-STARTPTS`: ffmpeg builds the filters anew when
    // the colors or the format of the pictures change on the way, STARTPTS
    // would be taken again there, and the frames that then seem to be from the
    // past would be dropped.
    let start = (info.video_start - info.format_start).max(0.0);
    let mut filters = vec![format!("setpts=PTS-{start:.6}/TB")];
    if info.interlaced {
        filters.push("bwdif=mode=send_frame:deint=interlaced".into());
    }
    filters.push(format!(
        "scale=in_color_matrix={}:flags=accurate_rnd+full_chroma_int+full_chroma_inp",
        input_matrix(info)
    ));
    filters.push(format!(
        "format={}",
        if info.bits > 8 { "rgb48be" } else { "rgb24" }
    ));
    let mut command = ffmpeg(&[], input);
    command
        .args(["-map", "0:V:0", "-an", "-sn", "-vf"])
        .arg(filters.join(","))
        .args(["-fps_mode", "cfr", "-r", &info.rate])
        .args(["-f", "image2pipe", "-c:v", "ppm", "pipe:1"]);
    command
}

/// Who encodes the result.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Encoder {
    /// x264 or x265: works everywhere, and keeps HDR10 numbers.
    Processor,
    /// NVIDIA's encoder, for where the processor would hold up the card.
    Nvidia,
    /// For tests: arguments that make ffmpeg fail at once.
    #[cfg(test)]
    Broken,
    /// For tests: fails at the thirteenth picture, which comes out at half the size.
    #[cfg(test)]
    BrokenLate,
}

impl Encoder {
    /// Whether it lives on the graphics card, which can be lost.
    fn on_card(self) -> bool {
        match self {
            Encoder::Processor => false,
            Encoder::Nvidia => true,
            #[cfg(test)]
            Encoder::Broken | Encoder::BrokenLate => true,
        }
    }
}

/// Pixels of the result that one thread of the processor encodes in a second.
/// Measured as 160 and 100 million on 16 threads, with the decoder running.
const X264_PIXELS_PER_THREAD: f64 = 10e6;
const X265_PIXELS_PER_THREAD: f64 = 6e6;

/// Whether the encoder of the processor needs longer for a picture than the
/// card needs for the network, so that the card would wait for it. The card
/// needs `nanoseconds` for a pixel of the source.
fn holds_up(
    source_pixels: f64,
    factor: usize,
    hevc: bool,
    nanoseconds: f64,
    threads: usize,
) -> bool {
    let per_thread = if hevc {
        X265_PIXELS_PER_THREAD
    } else {
        X264_PIXELS_PER_THREAD
    };
    // One thread is the decoder's.
    let speed = per_thread * threads.saturating_sub(1).max(1) as f64;
    let encoding = source_pixels * (factor * factor) as f64 / speed;
    let network = source_pixels * nanoseconds / 1e9;
    encoding > network
}

/// HEVC for what H.264 cannot do: pictures that are too large, or 10 bits.
fn uses_hevc(info: &VideoInfo, (width, height): (usize, usize)) -> bool {
    width.max(height) > MAX_H264_SIDE || info.bits > 8
}

fn pixel_format(encoder: Encoder, sixteen: bool) -> &'static str {
    match (sixteen, encoder) {
        (false, _) => "yuv420p",
        (true, Encoder::Nvidia) => "p010le",
        (true, _) => "yuv420p10le",
    }
}

/// The encoder and what belongs to it.
fn video_arguments(
    encoder: Encoder,
    hevc: bool,
    sixteen: bool,
    info: &VideoInfo,
    container: Container,
) -> Vec<String> {
    let mut arguments: Vec<String> = match (encoder, hevc) {
        // faster than medium: 1.8 times as fast, the same size and SSIM.
        (Encoder::Processor, false) => ["-c:v", "libx264", "-preset", "faster", "-crf", "18"]
            .map(String::from)
            .into(),
        // superfast at crf 18 against fast at 20: 1.4 to 2 times as fast, files
        // 4 to 8% larger, VMAF +1.
        (Encoder::Processor, true) => {
            let mut parameters = vec!["log-level=error".to_string()];
            parameters.extend(info.hdr.iter().cloned());
            let mut arguments: Vec<String> =
                ["-c:v", "libx265", "-preset", "superfast", "-crf", "18"]
                    .map(String::from)
                    .into();
            arguments.extend(["-x265-params".into(), parameters.join(":")]);
            arguments
        }
        // A constant QP: with `-cq` the encoder is held to a bit rate, and the
        // quality came out below x265's. Look-ahead, temporal AQ and B-frames
        // gave the same files at a constant QP.
        (Encoder::Nvidia, hevc) => {
            let (name, qp) = if hevc {
                ("hevc_nvenc", "23")
            } else {
                ("h264_nvenc", "21")
            };
            let mut arguments: Vec<String> = [
                "-c:v",
                name,
                "-preset",
                "p4",
                "-tune",
                "hq",
                "-rc",
                "constqp",
                "-qp",
                qp,
                "-spatial-aq",
                "1",
            ]
            .map(String::from)
            .into();
            if hevc && sixteen {
                arguments.extend(["-profile:v".into(), "main10".into()]);
            }
            arguments
        }
        #[cfg(test)]
        (Encoder::Broken, _) => ["-c:v", "no_such_encoder"].map(String::from).into(),
        // The last `-vf` is the one that counts.
        #[cfg(test)]
        (Encoder::BrokenLate, _) => [
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-vf",
            "scale=w=if(gt(n\\,11)\\,iw/2\\,iw):h=ih:eval=frame",
        ]
        .map(String::from)
        .into(),
    };
    if hevc && container == Container::Mp4 {
        arguments.extend(["-tag:v".into(), "hvc1".into()]);
    }
    arguments.extend(["-pix_fmt".into(), pixel_format(encoder, sixteen).into()]);
    arguments
}

/// Reads RGB pictures from stdin and makes the result: the picture, then the
/// sound and the rest of the source.
fn encoder_command(
    input: &Path,
    output: &Path,
    info: &VideoInfo,
    size: (usize, usize),
    container: Container,
    level: Level,
    encoder: Encoder,
) -> Command {
    let bt2020 = is_bt2020(info);
    let matrix = if bt2020 { "bt2020nc" } else { "bt709" };
    let sixteen = info.bits > 8;
    let hevc = uses_hevc(info, size);
    let pixel_format = pixel_format(encoder, sixteen);

    let mut filters = Vec::new();
    if let Some((top, bottom)) = info.sar {
        filters.push(format!("setsar={top}/{bottom}"));
    }
    // The files say "chroma on the left", the default of H.264 and HEVC, but
    // swscale puts it in the centre unless told, which shifts the colors by half
    // a pixel of the result.
    filters.push(format!(
        "scale=out_color_matrix={}:out_range=tv:out_h_chr_pos=0:out_v_chr_pos=128:flags=accurate_rnd+full_chroma_int",
        if bt2020 { "bt2020" } else { "bt709" }
    ));
    filters.push(format!("format={pixel_format}"));
    // Pictures from a pipe have no color properties, and the encoder takes them
    // from the frames.
    let known = |value: &Option<String>| value.clone().unwrap_or_else(|| "bt709".into());
    let (primaries, transfer) = (known(&info.primaries), known(&info.transfer));
    filters.push(format!(
        "setparams=range=tv:colorspace={matrix}:color_primaries={primaries}:color_trc={transfer}"
    ));

    let mut command = Command::new("ffmpeg");
    command
        .args(["-y", "-hide_banner", "-loglevel", "error", "-nostats"])
        .args(["-f", "rawvideo", "-pix_fmt"])
        .arg(if sixteen { "rgb48le" } else { "rgb24" })
        .args([
            "-s",
            &format!("{}x{}", size.0, size.1),
            "-framerate",
            &info.rate,
        ])
        // The sound is kept in step with the picture, which may start later.
        .args([
            "-itsoffset",
            &format!("{:.6}", info.video_start - info.format_start),
        ])
        .args(["-i", "pipe:0", "-i"])
        .arg(input)
        .args(["-map", "0:v:0"])
        .args(extra_arguments(info, container, level, 1))
        .args(["-map_metadata", "1", "-map_chapters", "1"])
        .arg("-vf")
        .arg(filters.join(","))
        .args(video_arguments(encoder, hevc, sixteen, info, container))
        .args(["-colorspace", matrix])
        .args(["-color_primaries", &primaries])
        .args(["-color_trc", &transfer])
        .args(["-color_range", "tv"]);
    if container == Container::Mp4 {
        command.args(["-movflags", "+faststart"]);
    }
    command.arg(output);
    command
}

/// The encoder of the processor, unless the card's saves time. Where the card's
/// cannot do it (no encoder, too large a picture, too many sessions), ffmpeg
/// ends at the first picture and `encode` starts again with the processor.
/// `nvidia` says whether NVIDIA's own driver is loaded.
fn choose_encoder(
    info: &VideoInfo,
    size: (usize, usize),
    factor: usize,
    nanoseconds: Option<f64>,
    threads: usize,
    nvidia: bool,
) -> Encoder {
    // Only x265 is known to write the HDR10 numbers.
    let Some(nanoseconds) = nanoseconds.filter(|_| nvidia && info.hdr.is_empty()) else {
        return Encoder::Processor;
    };
    if size.0 < SMALLEST_FOR_CARD.0 || size.1 < SMALLEST_FOR_CARD.1 {
        return Encoder::Processor;
    }
    let hevc = uses_hevc(info, size);
    let source_pixels = (size.0 * size.1) as f64 / (factor * factor) as f64;
    if holds_up(source_pixels, factor, hevc, nanoseconds, threads) {
        Encoder::Nvidia
    } else {
        Encoder::Processor
    }
}

// ---------------------------------------------------------------------------
// Pictures through the pipe
// ---------------------------------------------------------------------------

/// A kind of sample as ffmpeg's pipes have it: bytes, or 16 bits, which PPM
/// stores with the high byte first and `rgb48le` with the low byte first.
trait PipeSample: Sample {
    fn read_frame(
        stream: &mut impl Read,
        samples: usize,
        frame: &mut Vec<Self>,
        scratch: &mut Vec<u8>,
    ) -> std::io::Result<()>;

    /// The samples as bytes for the encoder. `scratch` is used when they have to
    /// be converted.
    fn bytes<'a>(samples: &'a [Self], scratch: &'a mut Vec<u8>) -> &'a [u8];
}

impl PipeSample for u8 {
    fn read_frame(
        stream: &mut impl Read,
        samples: usize,
        frame: &mut Vec<Self>,
        _: &mut Vec<u8>,
    ) -> std::io::Result<()> {
        frame.resize(samples, 0);
        stream.read_exact(frame)
    }

    fn bytes<'a>(samples: &'a [Self], _: &'a mut Vec<u8>) -> &'a [u8] {
        samples
    }
}

impl PipeSample for u16 {
    fn read_frame(
        stream: &mut impl Read,
        samples: usize,
        frame: &mut Vec<Self>,
        scratch: &mut Vec<u8>,
    ) -> std::io::Result<()> {
        scratch.resize(samples * 2, 0);
        stream.read_exact(scratch)?;
        frame.clear();
        frame.extend(
            scratch
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_be_bytes(*pair)),
        );
        Ok(())
    }

    fn bytes<'a>(samples: &'a [Self], scratch: &'a mut Vec<u8>) -> &'a [u8] {
        scratch.resize(samples.len() * 2, 0);
        for (pair, sample) in scratch.as_chunks_mut::<2>().0.iter_mut().zip(samples) {
            *pair = sample.to_le_bytes();
        }
        scratch
    }
}

/// `P6`, the size and the highest value of a sample. `None` at the end.
fn read_header(stream: &mut impl BufRead) -> Option<(usize, usize, u32)> {
    let mut header = String::new();
    for _ in 0..3 {
        if stream.read_line(&mut header).ok()? == 0 {
            return None;
        }
    }
    let mut fields = header.split_whitespace();
    (fields.next()? == "P6").then_some(())?;
    let mut number = || fields.next()?.parse::<u32>().ok();
    Some((number()? as usize, number()? as usize, number()?))
}

/// Pictures that are no longer in use come back here, so that a new one does
/// not have to be allocated and cleared: they are up to 25 MB each.
struct Pool<T> {
    free: Mutex<Vec<Vec<T>>>,
}

struct Pooled<T> {
    pixels: Vec<T>,
    pool: Arc<Pool<T>>,
}

impl<T> Drop for Pooled<T> {
    fn drop(&mut self) {
        let mut free = self.pool.free.lock().unwrap_or_else(|err| err.into_inner());
        if free.len() < 2 * QUEUE {
            free.push(std::mem::take(&mut self.pixels));
        }
    }
}

/// A picture that is waiting to be enlarged, and the part of it that differs
/// from the one before.
struct Work<T> {
    index: usize,
    frame: Arc<Pooled<T>>,
    /// `None` when the picture is the same as the one before.
    rect: Option<Rect>,
}

struct Done<T> {
    index: usize,
    rect: Option<Rect>,
    pixels: Vec<T>,
}

/// What has gone wrong, and what the other threads should know about it.
struct Stop<'a> {
    job: &'a Job,
    stopped: AtomicBool,
    /// The first problem that is not the user's cancelling or the encoder's.
    problem: Mutex<Option<String>>,
    programs: [&'a Running<'a>; 2],
}

impl Stop<'_> {
    fn is_set(&self) -> bool {
        self.stopped.load(Ordering::SeqCst) || self.job.is_cancelled()
    }

    /// Ends everything: the decoder, which would wait for room in the pipe, and
    /// the encoder, which would wait for pictures.
    fn halt(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        for program in self.programs {
            program.kill();
        }
    }

    fn fail(&self, message: String) {
        if !self.job.is_cancelled() {
            self.problem
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .get_or_insert(message);
        }
        self.halt();
    }
}

/// Everything the threads share.
struct Shared<'a, T> {
    up: &'a Upscaler<'a>,
    stop: Stop<'a>,
    size: (usize, usize),
    pool: Arc<Pool<T>>,
    expected: Option<f64>,
}

/// Enlarges the pictures that come out of `decoder` and writes them to
/// `encoder`. Returns how many were written.
fn pipeline<T: PipeSample>(
    shared: &Shared<'_, T>,
    first: (usize, usize, u32),
    mut pictures: impl BufRead + Send,
    mut encoder: impl Write + Send,
) {
    let (work_in, work_out) = sync_channel::<Work<T>>(QUEUE);
    let (done_in, done_out) = sync_channel::<Done<T>>(QUEUE);
    let work_out = Mutex::new(work_out);
    let workers = shared.up.workers();

    std::thread::scope(|scope| {
        scope.spawn(move || read_pictures(shared, first, &mut pictures, work_in));
        for _ in 0..workers {
            let done_in = done_in.clone();
            let work_out = &work_out;
            scope.spawn(move || enlarge_pictures(shared, work_out, done_in));
        }
        drop(done_in);
        write_pictures(shared, done_out, &mut encoder);
    });
    // The encoder gets the end of the pictures when it is dropped here.
}

fn read_pictures<T: PipeSample>(
    shared: &Shared<'_, T>,
    first: (usize, usize, u32),
    stream: &mut impl BufRead,
    work: SyncSender<Work<T>>,
) {
    let (width, height) = shared.size;
    let mut scratch = Vec::new();
    let mut previous: Option<Arc<Pooled<T>>> = None;
    let mut header = Some(first);
    for index in 0.. {
        if shared.stop.is_set() {
            break;
        }
        let Some(found) = header.take().or_else(|| read_header(stream)) else {
            break;
        };
        if (found.0, found.1) != (width, height) {
            shared.stop.fail("The size of the video changes.".into());
            break;
        }
        let mut pixels = shared
            .pool
            .free
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .pop()
            .unwrap_or_default();
        if T::read_frame(stream, width * height * 3, &mut pixels, &mut scratch).is_err() {
            // The decoder ended in the middle of a picture. Its exit status says
            // whether that is a problem.
            break;
        }
        let rect = match &previous {
            None => Some(Rect::whole(width, height)),
            Some(before) => changed_rect(&before.pixels, &pixels, (width, height), 3),
        };
        let frame = Arc::new(Pooled {
            pixels,
            pool: shared.pool.clone(),
        });
        previous = Some(frame.clone());
        if work.send(Work { index, frame, rect }).is_err() {
            break;
        }
    }
}

fn enlarge_pictures<T: PipeSample>(
    shared: &Shared<'_, T>,
    work: &Mutex<Receiver<Work<T>>>,
    done: SyncSender<Done<T>>,
) {
    let (width, height) = shared.size;
    let hooks = Hooks {
        progress: &|_| {},
        cancelled: &|| shared.stop.is_set(),
    };
    loop {
        let received = work.lock().unwrap_or_else(|err| err.into_inner()).recv();
        let Ok(Work { index, frame, rect }) = received else {
            break;
        };
        // After a failure the rest is only taken off the queue, so that the
        // reader does not wait for room.
        if shared.stop.is_set() {
            continue;
        }
        let pixels = match rect {
            None => Ok(Vec::new()),
            Some(rect) => {
                let source = Frame {
                    samples: &frame.pixels,
                    width,
                    height,
                    step: 3,
                    channels: 3,
                };
                shared.up.upscale_rect(&source, rect, hooks)
            }
        };
        match pixels {
            Ok(pixels) => {
                if done
                    .send(Done {
                        index,
                        rect,
                        pixels,
                    })
                    .is_err()
                {
                    break;
                }
            }
            Err(err) if shared.stop.is_set() => drop(err),
            Err(err) => shared.stop.fail(err.to_string()),
        }
    }
}

/// Puts the enlarged parts together in the order of the pictures and writes
/// each whole picture to the encoder.
fn write_pictures<T: PipeSample>(
    shared: &Shared<'_, T>,
    done: Receiver<Done<T>>,
    encoder: &mut impl Write,
) {
    let scale = shared.up.scale().factor();
    let (width, height) = shared.size;
    let mut canvas: Vec<T> = Vec::new();
    let mut scratch = Vec::new();
    let mut waiting = BTreeMap::new();
    let (mut next, mut written, mut broken) = (0_usize, 0_usize, false);
    for item in done {
        waiting.insert(item.index, item);
        while let Some(item) = waiting.remove(&next) {
            next += 1;
            if broken || shared.stop.is_set() {
                continue;
            }
            match item.rect {
                None => {}
                Some(rect) if rect == Rect::whole(width, height) => canvas = item.pixels,
                Some(rect) => {
                    let scaled = Rect {
                        x: rect.x * scale,
                        y: rect.y * scale,
                        width: rect.width * scale,
                        height: rect.height * scale,
                    };
                    paste(&mut canvas, width * scale, 3, scaled, &item.pixels);
                }
            }
            if encoder.write_all(T::bytes(&canvas, &mut scratch)).is_err() {
                // The encoder is gone. Its own message is the one to show.
                broken = true;
                shared.stop.halt();
                continue;
            }
            written += 1;
            if let Some(expected) = shared.expected {
                // Finished only when the encoder has exited.
                shared
                    .stop
                    .job
                    .report((written as f64 / expected).min(0.99) as f32);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The whole job
// ---------------------------------------------------------------------------

/// Makes a video `scale` times larger. The result is MP4, or Matroska when
/// `output` ends in `.mkv`.
pub fn upscale_video(input: &Path, output: &Path, scale: Scale, job: &Job) -> Result<()> {
    let plan = prepare(input, output, scale)?;
    let up = Upscaler::for_job(scale, job)?;
    let factor = scale.factor();
    let size = (
        plan.info.width as usize * factor,
        plan.info.height as usize * factor,
    );
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    let nvidia = Path::new("/proc/driver/nvidia/version").exists();
    let encoder = choose_encoder(&plan.info, size, factor, up.nanoseconds(), threads, nvidia);
    encode(&up, input, output, &plan, job, encoder)?;
    up.finish();
    Ok(())
}

/// Runs the job. The card's encoder dies with the card, which the network
/// survives: then the whole video is done again with the processor's.
fn encode(
    up: &Upscaler,
    input: &Path,
    output: &Path,
    plan: &Plan,
    job: &Job,
    encoder: Encoder,
) -> Result<()> {
    let mut ended = run(up, input, output, plan, job, encoder)?;
    let again = matches!(&ended, Ended::EncoderFailed(errors) if another_try_makes_sense(errors));
    if again && encoder.on_card() {
        // Said only when work is lost: where it cannot start, nothing is.
        if job.fraction() > 0.01 {
            job.note(Some("The card's encoder failed: starting again".into()));
        }
        // The progress never moves backwards on its own.
        job.restart();
        // `-y` overwrites what the first try left.
        ended = run(up, input, output, plan, job, Encoder::Processor)?;
    }
    match ended {
        Ended::Done => Ok(()),
        Ended::EncoderFailed(errors) => bail!("{}", ffmpeg_error(&errors)),
    }
}

/// Whether the processor's encoder could do better where the card's failed. A
/// full disk or a limit on the size of files fails the same way after as long
/// a time.
fn another_try_makes_sense(errors: &str) -> bool {
    !["No space left on device", "File too large"]
        .iter()
        .any(|message| errors.contains(message))
}

/// How `run` ended, when it was not cancelled and nothing else went wrong.
enum Ended {
    Done,
    /// The encoder exited with an error: what it wrote.
    EncoderFailed(String),
}

/// Everything that is known before the network is loaded, so that what cannot
/// work is found at once.
#[derive(Debug)]
struct Plan {
    info: VideoInfo,
    container: Container,
    level: Level,
}

fn prepare(input: &Path, output: &Path, scale: Scale) -> Result<Plan> {
    let container = match extension_of(output).as_str() {
        "mkv" => Container::Matroska,
        _ => Container::Mp4,
    };
    let info = probe(input)?;
    check_dimensions((info.width, info.height), scale)?;
    let level = choose_level(input, &info, container)?;
    Ok(Plan {
        info,
        container,
        level,
    })
}

fn run(
    up: &Upscaler,
    input: &Path,
    output: &Path,
    plan: &Plan,
    job: &Job,
    encoder: Encoder,
) -> Result<Ended> {
    let Plan {
        info,
        container,
        level,
    } = plan;
    let (container, level) = (*container, *level);
    let mut decoder = job
        .spawn(
            &mut decoder_command(input, info),
            Stdio::null(),
            Stdio::piped(),
        )
        .map_err(|err| match err.kind() {
            ErrorKind::NotFound => anyhow!("ffmpeg is not installed."),
            _ => anyhow!("Could not run ffmpeg: {err}"),
        })?;
    let mut pictures = BufReader::with_capacity(
        1 << 20,
        decoder
            .take_stdout()
            .context("Could not read from ffmpeg")?,
    );
    // The size comes from the first picture: that is what is really sent.
    let Some(first) = read_header(&mut pictures) else {
        decoder.kill();
        let errors = decoder.finish().context("Could not run ffmpeg")?;
        if job.is_cancelled() {
            bail!("Cancelled");
        }
        let message = errors.err().unwrap_or_default();
        if message.is_empty() || message.contains("does not contain any stream") {
            bail!("The video has no picture.");
        }
        bail!("{}", ffmpeg_error(&message));
    };
    let size = (first.0, first.1);
    check_dimensions((size.0 as u32, size.1 as u32), up.scale())?;

    let factor = up.scale().factor();
    let result_size = (size.0 * factor, size.1 * factor);
    let mut command = encoder_command(input, output, info, result_size, container, level, encoder);
    let mut encoder = job
        .spawn(&mut command, Stdio::piped(), Stdio::null())
        .context("Could not run ffmpeg")?;
    let stdin = encoder.take_stdin().context("Could not write to ffmpeg")?;

    let stop = Stop {
        job,
        stopped: AtomicBool::new(false),
        problem: Mutex::new(None),
        programs: [&decoder, &encoder],
    };
    let expected = info.duration.map(|seconds| (seconds * info.fps).max(1.0));
    let problem = if first.2 > 255 {
        drive::<u16>(up, stop, (size, first), pictures, stdin, expected)
    } else {
        drive::<u8>(up, stop, (size, first), pictures, stdin, expected)
    };
    // `stdin` is closed now, so the encoder finishes what it has.
    let encoded = encoder.finish().context("Could not run ffmpeg")?;
    let decoded = decoder.finish().context("Could not run ffmpeg")?;

    if job.is_cancelled() {
        bail!("Cancelled");
    }
    if let Some(message) = problem {
        bail!("{message}");
    }
    if let Err(errors) = encoded {
        return Ok(Ended::EncoderFailed(errors));
    }
    if let Err(errors) = decoded {
        bail!("{}", ffmpeg_error(&errors));
    }
    job.report(1.0);
    Ok(Ended::Done)
}

/// Runs the pipeline for one kind of sample. Returns what went wrong, if it was
/// not the user or the encoder.
fn drive<T: PipeSample>(
    up: &Upscaler,
    stop: Stop<'_>,
    (size, first): ((usize, usize), (usize, usize, u32)),
    pictures: impl BufRead + Send,
    encoder: impl Write + Send,
    expected: Option<f64>,
) -> Option<String> {
    let shared = Shared::<T> {
        up,
        stop,
        size,
        pool: Arc::new(Pool {
            free: Mutex::new(Vec::new()),
        }),
        expected,
    };
    pipeline(&shared, first, pictures, encoder);
    let problem = shared.stop.problem.lock();
    problem.ok().and_then(|mut found| found.take())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rate_follows_the_file_unless_it_is_a_guess() {
        let rate = |declared, average| choose_rate(declared, average).0;
        assert_eq!(rate(Some((30000, 1001)), Some((30000, 1001))), "30000/1001");
        assert_eq!(rate(Some((25, 1)), Some((25, 1))), "25");
        // A variable rate with a declared maximum that is much too high.
        assert_eq!(rate(Some((90000, 1)), Some((29, 1))), "30");
        assert_eq!(rate(Some((90000, 1)), Some((7, 1))), "24");
        assert_eq!(rate(Some((90000, 1)), Some((200, 1))), "200");
        assert_eq!(rate(Some((60, 1)), Some((14, 1))), "60");
        assert_eq!(rate(None, None), "25");
        assert_eq!(rate(Some((0, 0)), Some((15, 1))), "15");
    }

    /// `BENCH="photo.jpg:2 clip.mp4:4" cargo test --release bench_upscale -- --ignored --nocapture`
    #[test]
    #[ignore = "benchmark"]
    fn bench_upscale() {
        let dir = temp_dir("bench");
        for pair in std::env::var("BENCH").unwrap_or_default().split(' ') {
            let Some((input, factor)) = pair.rsplit_once(':') else {
                continue;
            };
            let scale = if factor == "4" {
                Scale::Four
            } else {
                Scale::Two
            };
            let output = dir.join(format!(
                "out.{}",
                crate::convert::upscaled_extension(Path::new(input))
            ));
            let start = std::time::Instant::now();
            let result =
                crate::convert::upscale_file(Path::new(input), &output, scale, &Job::default());
            println!(
                "{input} {}x {:8.0} ms {}",
                scale.factor(),
                start.elapsed().as_secs_f64() * 1000.0,
                result.map_or_else(|err| format!("{err:#}"), |()| String::new())
            );
            let _ = std::fs::remove_file(&output);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    use crate::upscale::testing::{engine, take_turn};
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("upscale-video-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn have_ffmpeg() -> bool {
        Command::new("ffmpeg").arg("-version").output().is_ok()
            && Command::new("ffprobe").arg("-version").output().is_ok()
    }

    /// Makes a file with ffmpeg: the words of `arguments` and then the path.
    fn make(arguments: &str, path: &Path) {
        let made = Command::new("ffmpeg")
            .args(["-v", "error", "-y"])
            .args(arguments.split_whitespace())
            .arg(path)
            .output()
            .unwrap();
        assert!(
            made.status.success(),
            "{}",
            String::from_utf8_lossy(&made.stderr)
        );
    }

    /// One value of a stream, like `width` of `v:0`.
    fn field(path: &Path, stream: &str, key: &str) -> String {
        let output = Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", stream])
            .args(["-show_entries", &format!("stream={key}"), "-of", "csv=p=0"])
            .arg(path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn format_field(path: &Path, key: &str) -> f64 {
        let output = Command::new("ffprobe")
            .args(["-v", "error", "-show_entries", &format!("format={key}")])
            .args(["-of", "csv=p=0"])
            .arg(path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap()
    }

    /// Counts the frames by decoding them, as the container may not know.
    fn count_frames(path: &Path) -> usize {
        let output = Command::new("ffprobe")
            .args(["-v", "error", "-count_frames", "-select_streams", "v:0"])
            .args(["-show_entries", "stream=nb_read_frames", "-of", "csv=p=0"])
            .arg(path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap()
    }

    /// Like `upscale_video`, with a network that several clips share.
    fn upscale(up: &Upscaler, input: &Path, output: &Path) -> Result<()> {
        encode_with(up, input, output, Encoder::Processor)
    }

    fn encode_with(up: &Upscaler, input: &Path, output: &Path, encoder: Encoder) -> Result<()> {
        let plan = prepare(input, output, up.scale())?;
        encode(up, input, output, &plan, &Job::default(), encoder)
    }

    fn info(width: u32, height: u32, bits: u32) -> VideoInfo {
        VideoInfo {
            width,
            height,
            bits,
            rate: "25".into(),
            fps: 25.0,
            ..Default::default()
        }
    }

    /// The words that follow `key` in a command, up to the next option.
    fn after(command: &Command, key: &str) -> String {
        let arguments: Vec<_> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        let at = arguments
            .iter()
            .position(|argument| argument == key)
            .unwrap();
        arguments[at + 1].clone()
    }

    fn joined(encoder: Encoder, hevc: bool, sixteen: bool, container: Container) -> String {
        let mut found = info(64, 64, if sixteen { 10 } else { 8 });
        found.hdr = vec!["max-cll=1000,400".into()];
        video_arguments(encoder, hevc, sixteen, &found, container).join(" ")
    }

    #[test]
    fn each_encoder_gets_its_own_arguments() {
        use Container::{Matroska, Mp4};
        use Encoder::{Nvidia, Processor};
        assert_eq!(
            joined(Processor, false, false, Mp4),
            "-c:v libx264 -preset faster -crf 18 -pix_fmt yuv420p"
        );
        assert_eq!(
            joined(Processor, true, true, Mp4),
            "-c:v libx265 -preset superfast -crf 18 -x265-params log-level=error:max-cll=1000,400 -tag:v hvc1 -pix_fmt yuv420p10le"
        );
        assert_eq!(
            joined(Nvidia, false, false, Mp4),
            "-c:v h264_nvenc -preset p4 -tune hq -rc constqp -qp 21 -spatial-aq 1 -pix_fmt yuv420p"
        );
        let hevc = "-c:v hevc_nvenc -preset p4 -tune hq -rc constqp -qp 23 -spatial-aq 1";
        assert_eq!(
            joined(Nvidia, true, false, Mp4),
            format!("{hevc} -tag:v hvc1 -pix_fmt yuv420p")
        );
        assert_eq!(
            joined(Nvidia, true, false, Matroska),
            format!("{hevc} -pix_fmt yuv420p")
        );
        assert_eq!(
            joined(Nvidia, true, true, Matroska),
            format!("{hevc} -profile:v main10 -pix_fmt p010le")
        );
    }

    #[test]
    fn the_filter_and_the_format_follow_the_encoder() {
        let command = |encoder, bits| {
            let found = info(64, 64, bits);
            encoder_command(
                Path::new("in.mp4"),
                Path::new("out.mp4"),
                &found,
                (128, 128),
                Container::Mp4,
                Level::Copy,
                encoder,
            )
        };
        let filter = after(&command(Encoder::Nvidia, 10), "-vf");
        assert!(filter.contains("format=p010le,"), "{filter}");
        assert!(
            filter.contains("out_h_chr_pos=0:out_v_chr_pos=128"),
            "{filter}"
        );
        assert!(after(&command(Encoder::Processor, 8), "-vf").contains("format=yuv420p,"));
    }

    #[test]
    fn the_processor_holds_up_the_card_only_when_it_is_slower() {
        // 2x: x264 at 16 threads does 150 million pixels of the result a second.
        assert!(!holds_up(2.07e6, 2, false, 40.0, 16));
        assert!(holds_up(2.07e6, 2, false, 12.0, 16));
        assert!(!holds_up(2.07e6, 2, false, 400.0, 16));
        // x265 is slower, 4x makes more pixels.
        assert!(holds_up(0.92e6, 4, true, 40.0, 16));
        // A processor with fewer threads is slower.
        assert!(holds_up(2.07e6, 2, false, 40.0, 4));
        assert!(holds_up(1e6, 2, false, 1.0, 1));
    }

    #[test]
    fn the_cards_encoder_is_chosen_only_where_it_saves_time() {
        use Encoder::{Nvidia, Processor};
        let choose = |(width, height): (u32, u32), factor, nanoseconds, hdr: bool, nvidia| {
            let mut found = info(width, height, 8);
            if hdr {
                found.hdr = vec!["max-cll=1000,400".into()];
            }
            let size = (width as usize * factor, height as usize * factor);
            choose_encoder(&found, size, factor, nanoseconds, 16, nvidia)
        };
        assert_eq!(choose((1920, 1080), 2, Some(40.0), false, true), Processor);
        assert_eq!(choose((1280, 720), 4, Some(40.0), false, true), Nvidia);
        assert_eq!(choose((1920, 1080), 4, Some(40.0), false, true), Nvidia);
        assert_eq!(choose((640, 360), 4, Some(40.0), false, true), Nvidia);
        assert_eq!(choose((1920, 1080), 2, Some(12.0), false, true), Nvidia);
        assert_eq!(choose((1920, 1080), 2, Some(400.0), false, true), Processor);
        // HDR10 numbers only x265 writes, and an unknown speed is no reason.
        assert_eq!(choose((1920, 1080), 4, Some(40.0), true, true), Processor);
        assert_eq!(choose((1920, 1080), 4, None, false, true), Processor);
        // The card's encoders refuse very small results: 32x32, 68x52, 140x100.
        assert_eq!(choose((16, 16), 2, Some(1.0), false, true), Processor);
        assert_eq!(choose((70, 50), 2, Some(1.0), false, true), Processor);
        assert_eq!(choose((159, 100), 1, Some(1.0), false, true), Processor);
        assert_eq!(choose((160, 63), 1, Some(1.0), false, true), Processor);
        assert_eq!(choose((160, 64), 1, Some(1.0), false, true), Nvidia);
        // Without NVIDIA's driver there is no encoder to ask.
        assert_eq!(choose((1280, 720), 4, Some(40.0), false, false), Processor);
    }

    #[test]
    fn a_full_disk_is_no_reason_to_try_again() {
        // What ffmpeg wrote for `-f mp4 /dev/full`, and for a limit on file size.
        let full = "[out#0/mp4 @ 0x1] Could not write header (incorrect codec parameters ?): No space left on device\n[vf#0:0 @ 0x2] Task finished with error: No space left on device";
        let limit = "[out#0/matroska @ 0x1] Error writing trailer: File too large";
        assert!(!another_try_makes_sense(full));
        assert!(!another_try_makes_sense(limit));
        let session = "[h264_nvenc @ 0x1] OpenEncodeSessionEx failed: unsupported device (2)";
        assert!(another_try_makes_sense(session));
        assert!(another_try_makes_sense(""));
    }

    #[test]
    fn a_full_disk_gives_its_own_message() {
        let Some((_turn, up)) = engine(Scale::Two).filter(|_| have_ffmpeg()) else {
            return;
        };
        let dir = temp_dir("full");
        let input = dir.join("in.mp4");
        make(
            "-f lavfi -i testsrc2=s=128x72:r=10:d=1 -c:v libx264 -pix_fmt yuv420p",
            &input,
        );
        // Writing to /dev/full fails like a disk without room.
        let output = dir.join("out.mp4");
        std::os::unix::fs::symlink("/dev/full", &output).unwrap();
        let err = encode_with(&up, &input, &output, Encoder::Processor).unwrap_err();
        assert!(err.to_string().contains("No space left"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_cards_encoder_failing_is_tried_once_more_with_the_processor() {
        let Some((_turn, up)) = engine(Scale::Two).filter(|_| have_ffmpeg()) else {
            return;
        };
        let dir = temp_dir("fallback");
        let input = dir.join("in.mp4");
        make(
            "-f lavfi -i testsrc2=s=128x72:r=50:d=8 -c:v libx264 -pix_fmt yuv420p",
            &input,
        );
        let output = dir.join("out.mp4");
        // The failed try leaves a file, which the second one writes over.
        std::fs::write(&output, b"unfinished").unwrap();
        let plan = prepare(&input, &output, Scale::Two).unwrap();
        let job = Job::default();
        encode(&up, &input, &output, &plan, &job, Encoder::Broken).unwrap();
        assert_eq!(count_frames(&output), 400);
        assert_eq!(field(&output, "v:0", "codec_name"), "h264");
        assert_eq!(field(&output, "v:0", "width"), "256");
        assert_eq!(job.fraction(), 1.0);
        // A few pictures may get into the pipe of an encoder that dies at once, but
        // under 1% of the video. It failed before any work was done: nothing is lost, nothing is said.
        assert_eq!(job.noted(), None);
        // Failing after some pictures loses work, which the note tells.
        let late = Job::default();
        encode(&up, &input, &output, &plan, &late, Encoder::BrokenLate).unwrap();
        assert_eq!(count_frames(&output), 400);
        assert_eq!(field(&output, "v:0", "width"), "256");
        assert_eq!(late.fraction(), 1.0);
        assert!(late.noted().unwrap().contains("encoder failed"));
        // The processor's own failure is not tried again.
        let err = encode(
            &up,
            &input,
            &dir.join("no").join("out.mp4"),
            &plan,
            &job,
            Encoder::Processor,
        )
        .unwrap_err();
        assert!(err.to_string().contains("No such file"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_color_sits_where_the_file_says_not_half_a_pixel_off() {
        if !have_ffmpeg() {
            return;
        }
        let command = encoder_command(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &info(16, 4, 8),
            (16, 4),
            Container::Mp4,
            Level::Copy,
            Encoder::Processor,
        );
        // Red up to column 6, blue from column 7: the edge is inside a pair of
        // columns, and the sample at the left one of the pair must still be red.
        let picture = "color=red:s=16x4:d=0.04,format=rgb24,drawbox=x=7:w=9:h=4:color=blue:t=fill";
        let made = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", picture, "-vf"])
            .arg(after(&command, "-vf"))
            .args([
                "-frames:v",
                "1",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "yuv420p",
                "-",
            ])
            .output()
            .unwrap();
        assert!(made.status.success());
        // After the 16 x 4 luma samples: the first row of U, 8 samples.
        let first_row = &made.stdout[64..72];
        // Red has U 102 and blue 240: the mean is 171, the left siting 151.
        assert!(first_row[3] < 160, "{first_row:?}");
        assert!(first_row[2] < 110 && first_row[4] > 200, "{first_row:?}");
    }

    #[test]
    fn the_cards_own_encoder_makes_a_right_video() {
        let Some((_turn, up)) = engine(Scale::Four).filter(|_| have_ffmpeg()) else {
            return;
        };
        let dir = temp_dir("nvenc");
        for (name, bits, codec) in [("8", "yuv420p", "h264"), ("10", "yuv420p10le", "hevc")] {
            let input = dir.join(format!("{name}.mkv"));
            let (library, tag) = if name == "8" {
                ("libx264", "")
            } else {
                ("libx265", "-x265-params log-level=error")
            };
            make(
                &format!(
                    "-f lavfi -i testsrc2=s=96x64:r=10:d=1 -c:v {library} -pix_fmt {bits} {tag}"
                ),
                &input,
            );
            let found = probe(&input).unwrap();
            let size = (found.width as usize * 4, found.height as usize * 4);
            // Where the card has no encoder `encode` would use the processor's.
            let works = Command::new("ffmpeg")
                .args(["-v", "error", "-nostdin", "-f", "lavfi", "-i"])
                .arg(format!("color=s={}x{}:r=10", size.0, size.1))
                .args(["-frames:v", "1", "-vf"])
                .arg(format!(
                    "format={}",
                    pixel_format(Encoder::Nvidia, bits != "yuv420p")
                ))
                .args(video_arguments(
                    Encoder::Nvidia,
                    uses_hevc(&found, size),
                    bits != "yuv420p",
                    &found,
                    Container::Mp4,
                ))
                .args(["-f", "null", "-"])
                .output()
                .unwrap()
                .status
                .success();
            if !works {
                continue; // No card with an encoder here.
            }
            let output = dir.join(format!("{name}-up.mp4"));
            encode_with(&up, &input, &output, Encoder::Nvidia).unwrap();
            assert_eq!(count_frames(&output), 10);
            assert_eq!(field(&output, "v:0", "width"), "384");
            assert_eq!(field(&output, "v:0", "height"), "256");
            assert_eq!(field(&output, "v:0", "codec_name"), codec);
            assert_eq!(field(&output, "v:0", "pix_fmt"), bits);
            assert_eq!(field(&output, "v:0", "color_space"), "bt709");
            assert_eq!(field(&output, "v:0", "color_range"), "tv");
            assert_eq!(field(&output, "v:0", "chroma_location"), "left");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The mean of every channel of a frame, from ffmpeg's own decoding.
    fn mean_color(path: &Path, frame: usize, size: &str) -> [f64; 3] {
        let output = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args([
                "-vf",
                &format!("select=eq(n\\,{frame}),scale={size}:flags=area"),
            ])
            .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
            .output()
            .unwrap()
            .stdout;
        let pixels = output.len() / 3;
        let mut sums = [0.0; 3];
        for pixel in output.as_chunks::<3>().0 {
            for (sum, value) in sums.iter_mut().zip(pixel) {
                *sum += f64::from(*value);
            }
        }
        sums.map(|sum| sum / pixels as f64)
    }

    #[test]
    fn video_sizes_sound_and_length_stay() {
        let Some((_turn, up)) = engine(Scale::Two).filter(|_| have_ffmpeg()) else {
            return;
        };
        let dir = temp_dir("basic");
        let input = dir.join("in.mp4");
        make(
            "-f lavfi -i testsrc2=s=128x96:r=25:d=2 -f lavfi -i sine=d=2 -c:v libx264 -pix_fmt yuv420p -c:a aac",
            &input,
        );
        let output = dir.join("out.mp4");
        upscale(&up, &input, &output).unwrap();
        assert_eq!(field(&output, "v:0", "width"), "256");
        assert_eq!(field(&output, "v:0", "height"), "192");
        assert_eq!(count_frames(&output), 50);
        let (before, after) = (
            format_field(&input, "duration"),
            format_field(&output, "duration"),
        );
        assert!((before - after).abs() < 0.05, "{before} {after}");
        // The sound is copied, not encoded again.
        let sound = |path: &Path| {
            let output = Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(path)
                .args(["-map", "0:a", "-c", "copy", "-f", "md5", "-"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).to_string()
        };
        assert!(sound(&input).starts_with("MD5="));
        assert_eq!(sound(&input), sound(&output));
        // The picture says what it is.
        assert_eq!(field(&output, "v:0", "pix_fmt"), "yuv420p");
        assert_eq!(field(&output, "v:0", "color_range"), "tv");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn odd_sizes_variable_rates_and_turned_pictures_work() {
        let Some((_turn, up)) = engine(Scale::Two).filter(|_| have_ffmpeg()) else {
            return;
        };
        let dir = temp_dir("odd");
        // 161 × 121 cannot be YUV 4:2:0, so the source is 4:4:4.
        let odd = dir.join("odd.mkv");
        make(
            "-f lavfi -i testsrc2=s=164x124:r=10:d=1 -vf format=yuv444p,crop=161:121 -c:v ffv1",
            &odd,
        );
        let output = dir.join("odd-up.mp4");
        upscale(&up, &odd, &output).unwrap();
        assert_eq!(field(&output, "v:0", "width"), "322");
        assert_eq!(field(&output, "v:0", "height"), "242");
        assert_eq!(count_frames(&output), 10);

        // Frames at uneven times keep the length of the video.
        let variable = dir.join("variable.mkv");
        make(
            "-f lavfi -i testsrc2=s=96x64:r=25:d=2 -vf setpts=if(lt(N\\,25)\\,N/(25*TB)\\,(25+(N-25)*2)/(25*TB)) -fps_mode vfr -c:v ffv1",
            &variable,
        );
        let output = dir.join("variable-up.mp4");
        upscale(&up, &variable, &output).unwrap();
        let (before, after) = (
            format_field(&variable, "duration"),
            format_field(&output, "duration"),
        );
        assert!((before - after).abs() < 0.1, "{before} {after}");

        // A phone's picture is stored sideways and shown turned.
        let sideways = dir.join("sideways.mp4");
        let plain = dir.join("plain.mp4");
        make(
            "-f lavfi -i testsrc2=s=128x64:r=10:d=1 -c:v libx264 -pix_fmt yuv420p",
            &plain,
        );
        make(
            &format!("-display_rotation 90 -i {} -c copy", plain.display()),
            &sideways,
        );
        let output = dir.join("sideways-up.mp4");
        upscale(&up, &sideways, &output).unwrap();
        let (width, height) = (
            field(&output, "v:0", "width"),
            field(&output, "v:0", "height"),
        );
        assert_eq!((width.as_str(), height.as_str()), ("128", "256"));
        // The rotation is in the pixels now, not in the metadata.
        assert!(!field(&output, "v:0", "side_data_list").contains("rotation"));
        assert_eq!(probe(&sideways).unwrap().width, 64);

        // Pixels that are not square stay so, and turn with the picture.
        let wide = dir.join("wide.mp4");
        make(
            &format!(
                "-i {} -vf setsar=4/3 -c:v libx264 -pix_fmt yuv420p",
                plain.display()
            ),
            &wide,
        );
        let output = dir.join("wide-up.mp4");
        upscale(&up, &wide, &output).unwrap();
        assert_eq!(field(&output, "v:0", "sample_aspect_ratio"), "4:3");
        let turned = dir.join("turned.mp4");
        make(
            &format!("-display_rotation 90 -i {} -c copy", wide.display()),
            &turned,
        );
        let output = dir.join("turned-up.mp4");
        upscale(&up, &turned, &output).unwrap();
        assert_eq!(field(&output, "v:0", "sample_aspect_ratio"), "3:4");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn colors_that_change_on_the_way_do_not_cut_the_video() {
        if !have_ffmpeg() {
            return;
        }
        let dir = temp_dir("change");
        let mut stream = Vec::new();
        for value in [1, 6] {
            let part = dir.join(format!("{value}.h264"));
            make(
                &format!(
                    "-f lavfi -i testsrc2=s=64x48:r=25:d=1 -c:v libx264 -pix_fmt yuv420p -bsf:v h264_metadata=colour_primaries={value}:transfer_characteristics={value}:matrix_coefficients={value}"
                ),
                &part,
            );
            stream.extend(std::fs::read(&part).unwrap());
        }
        let joined = dir.join("joined.h264");
        std::fs::write(&joined, stream).unwrap();
        let input = dir.join("in.mp4");
        make(&format!("-r 25 -i {} -c copy", joined.display()), &input);
        let info = probe(&input).unwrap();
        let output = decoder_command(&input, &info).output().unwrap();
        let picture = b"P6\n64 48\n255\n".len() + 64 * 48 * 3;
        // ffmpeg itself may leave one out at the seam.
        assert!(
            output.stdout.len() / picture >= 49,
            "{}",
            output.stdout.len() / picture
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ten_bits_and_their_tags_stay() {
        let Some((_turn, up)) = engine(Scale::Two).filter(|_| have_ffmpeg()) else {
            return;
        };
        let dir = temp_dir("hdr");
        let input = dir.join("hdr.mp4");
        let made = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=128x72:r=10:d=1"])
            .args(["-vf", "setparams=range=tv:colorspace=bt2020nc:color_primaries=bt2020:color_trc=smpte2084"])
            .args(["-c:v", "libx265", "-pix_fmt", "yuv420p10le", "-tag:v", "hvc1"])
            .args(["-colorspace", "bt2020nc", "-color_primaries", "bt2020"])
            .args(["-color_trc", "smpte2084", "-color_range", "tv"])
            .args(["-x265-params", "log-level=error:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1):max-cll=1000,400"])
            .arg(&input)
            .output()
            .unwrap();
        if !made.status.success() {
            return; // This ffmpeg has no 10-bit HEVC.
        }
        let output = dir.join("hdr-up.mp4");
        upscale(&up, &input, &output).unwrap();
        assert_eq!(field(&output, "v:0", "pix_fmt"), "yuv420p10le");
        assert_eq!(field(&output, "v:0", "codec_name"), "hevc");
        for (key, wanted) in [
            ("color_space", "bt2020nc"),
            ("color_primaries", "bt2020"),
            ("color_transfer", "smpte2084"),
            ("color_range", "tv"),
        ] {
            assert_eq!(field(&output, "v:0", key), wanted, "{key}");
        }
        // The brightness of the mastering display is kept too.
        let info = probe(&input).unwrap();
        assert!(
            info.hdr
                .iter()
                .any(|part| part.starts_with("master-display="))
                && info.hdr.len() == 2,
            "{:?}",
            info.hdr
        );
        let frames = |path: &Path| {
            let output = Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-read_intervals",
                    "%+#1",
                ])
                .args(["-show_frames", "-show_entries", "frame=side_data_list"])
                .arg(path)
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).to_string()
        };
        let found = frames(&output);
        assert!(found.contains("max_luminance=10000000/10000"), "{found}");
        assert!(found.contains("max_content=1000"), "{found}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_sound_stays_in_step_with_a_late_or_early_picture() {
        let Some((_turn, up)) = engine(Scale::Two).filter(|_| have_ffmpeg()) else {
            return;
        };
        let dir = temp_dir("sync");
        let start = |path: &Path, stream: &str| -> f64 {
            field(path, stream, "start_time").parse().unwrap()
        };
        for (name, video_offset, audio_offset) in [("late", 0.5, 0.0), ("early", 0.0, 0.5)] {
            let input = dir.join(format!("{name}.mkv"));
            make(
                &format!(
                    "-itsoffset {video_offset} -f lavfi -i testsrc2=s=96x64:r=25:d=2 -itsoffset {audio_offset} -f lavfi -i sine=d=2 -c:v ffv1 -c:a flac"
                ),
                &input,
            );
            let output = dir.join(format!("{name}-up.mp4"));
            upscale(&up, &input, &output).unwrap();
            let difference = |path: &Path| start(path, "v:0") - start(path, "a:0");
            let (before, after) = (difference(&input), difference(&output));
            assert!((before - after).abs() <= 0.04, "{name}: {before} {after}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn matroska_keeps_subtitles_and_mp4_gets_its_sound_encoded_when_needed() {
        let Some((_turn, up)) = engine(Scale::Two).filter(|_| have_ffmpeg()) else {
            return;
        };
        let dir = temp_dir("extras");
        let subtitles = dir.join("subs.srt");
        std::fs::write(&subtitles, "1\n00:00:00,100 --> 00:00:00,900\nHello\n\n").unwrap();
        let input = dir.join("in.mkv");
        make(
            &format!(
                "-f lavfi -i testsrc2=s=96x64:r=10:d=1 -f lavfi -i sine=d=1 -i {} -c:v ffv1 -c:a flac -c:s srt",
                subtitles.display()
            ),
            &input,
        );
        let output = dir.join("out.mkv");
        upscale(&up, &input, &output).unwrap();
        assert_eq!(field(&output, "s:0", "codec_name"), "subrip");
        assert_eq!(field(&output, "a:0", "codec_name"), "flac");

        // The same in MP4: the text goes along, and FLAC is not copied.
        let output = dir.join("out.mp4");
        upscale(&up, &input, &output).unwrap();
        assert_eq!(field(&output, "s:0", "codec_name"), "mov_text");

        // Raw sound in a MOV cannot be copied into MP4.
        let mov = dir.join("raw.mov");
        make(
            "-f lavfi -i testsrc2=s=96x64:r=10:d=1 -f lavfi -i sine=d=1 -c:v libx264 -pix_fmt yuv420p -c:a pcm_s16le",
            &mov,
        );
        let output = dir.join("raw-up.mp4");
        upscale(&up, &mov, &output).unwrap();
        assert_eq!(field(&output, "a:0", "codec_name"), "aac");
        assert_eq!(count_frames(&output), 10);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn colors_stay_where_they_were() {
        let Some((_turn, up)) = engine(Scale::Two).filter(|_| have_ffmpeg()) else {
            return;
        };
        let dir = temp_dir("colors");
        // A source with large flat areas, so that the network changes nothing.
        for (name, size, frame_size) in
            [("hd", "1280x720", "640x360"), ("sd", "640x360", "320x180")]
        {
            let input = dir.join(format!("{name}.mp4"));
            make(
                &format!("-f lavfi -i smptebars=s={size}:r=5:d=1 -c:v libx264 -pix_fmt yuv420p"),
                &input,
            );
            let output = dir.join(format!("{name}-up.mp4"));
            upscale(&up, &input, &output).unwrap();
            let (before, after) = (
                mean_color(&input, 2, frame_size),
                mean_color(&output, 2, frame_size),
            );
            for (before, after) in before.iter().zip(after) {
                assert!((before - after).abs() <= 1.5, "{name}: {before} {after}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelling_leaves_nothing_and_stops_both_programs() {
        let Some(_turn) = take_turn().filter(|_| have_ffmpeg()) else {
            return;
        };
        let dir = temp_dir("cancel");
        let input = dir.join("in.mp4");
        make(
            "-f lavfi -i testsrc2=s=640x360:r=25:d=20 -c:v libx264 -pix_fmt yuv420p",
            &input,
        );
        let output = dir.join("out.mp4");
        std::fs::write(&output, b"").unwrap();
        let job = Arc::new(Job::default());
        let canceller = job.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(2500));
            canceller.cancel();
        });
        let start = std::time::Instant::now();
        let watcher = job.clone();
        let progress = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(2200));
            watcher.fraction()
        });
        let err = crate::convert::upscale_file(&input, &output, Scale::Two, &job).unwrap_err();
        handle.join().unwrap();
        // It had shown some progress, but is not done.
        let shown = progress.join().unwrap();
        assert!(shown > 0.0 && shown < 0.99, "{shown}");
        assert_eq!(err.to_string(), "Cancelled");
        assert!(start.elapsed().as_secs() < 12);
        assert!(!output.exists());
        // Neither ffmpeg is left, whatever it was working on.
        let left = Command::new("pgrep")
            .args(["-f", &format!("{}", input.display())])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&left.stdout).trim().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dying_encoder_ends_the_job_with_its_message() {
        let Some((_turn, up)) = engine(Scale::Two).filter(|_| have_ffmpeg()) else {
            return;
        };
        let dir = temp_dir("dying");
        let input = dir.join("in.mp4");
        make(
            "-f lavfi -i testsrc2=s=128x72:r=25:d=20 -c:v libx264 -pix_fmt yuv420p",
            &input,
        );
        let start = std::time::Instant::now();
        let err = upscale(&up, &input, &dir.join("missing").join("out.mp4")).unwrap_err();
        assert!(start.elapsed().as_secs() < 10);
        assert!(err.to_string().contains("No such file"), "{err}");
        // A file that is no video is not a hang or a crash either.
        let text = dir.join("text.mp4");
        std::fs::write(&text, "not a video at all").unwrap();
        assert!(prepare(&text, &dir.join("out.mp4"), Scale::Two).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lost_card_does_not_end_a_video() {
        let Some((_turn, mut up)) = engine(Scale::Two).filter(|_| have_ffmpeg()) else {
            return;
        };
        if !up.on_gpu() {
            return;
        }
        up.no_pauses();
        let dir = temp_dir("lost");
        let input = dir.join("in.mp4");
        make(
            "-f lavfi -i testsrc2=s=128x72:r=10:d=2 -c:v libx264 -pix_fmt yuv420p",
            &input,
        );
        up.broken.store(1, std::sync::atomic::Ordering::SeqCst);
        let output = dir.join("out.mp4");
        upscale(&up, &input, &output).unwrap();
        assert_eq!(count_frames(&output), 20);
        assert!(up.reloads() >= 1);
        // For good: after three tries the processor does the rest of the video.
        up.broken.store(2, std::sync::atomic::Ordering::SeqCst);
        let again = dir.join("again.mp4");
        upscale(&up, &input, &again).unwrap();
        assert!(!up.on_gpu());
        assert_eq!(count_frames(&again), 20);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_is_not_a_video_is_refused_early() {
        if !have_ffmpeg() {
            return;
        }
        let dir = temp_dir("refuse");
        let sound = dir.join("sound.mp3");
        make("-f lavfi -i sine=d=1 -c:a libmp3lame", &sound);
        let err = prepare(&sound, &dir.join("out.mp4"), Scale::Two).unwrap_err();
        assert_eq!(err.to_string(), "The video has no picture.");
        assert_eq!(
            check_dimensions((4097, 100), Scale::Two)
                .unwrap_err()
                .to_string(),
            "The result would be larger than 8K."
        );
        assert!(check_dimensions((2048, 100), Scale::Four).is_ok());
        assert_eq!(container_extension(Path::new("a.WebM")), "mkv");
        assert_eq!(container_extension(Path::new("a.mov")), "mp4");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
