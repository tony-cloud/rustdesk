#!/usr/bin/env python3
"""Make synthetic two-frame access-unit fixtures and native FFmpeg references."""

import argparse
import base64
import hashlib
import json
import struct
import subprocess
import tempfile
from pathlib import Path


WIDTH, HEIGHT = 64, 48
SAMPLES = {"detailEven": (6, 8), "detailOdd": (7, 8), "patch": (48, 36)}
VPX = ["-deadline", "realtime", "-cpu-used", "6", "-lag-in-frames", "0", "-b:v", "1M"]
STREAMS = (
    ("vp8", "VP8", "yuv420p", "ivf", ["-c:v", "libvpx", *VPX, "-crf", "4"]),
    ("vp9", "VP9", "yuv420p", "ivf", ["-c:v", "libvpx-vp9", *VPX, "-crf", "0", "-profile:v", "0", "-lossless", "1"]),
    ("vp9-i444", "VP9", "yuv444p", "ivf", ["-c:v", "libvpx-vp9", *VPX, "-crf", "0", "-profile:v", "1", "-lossless", "1"]),
    ("av1", "AV1", "yuv420p", "ivf", []),
    ("av1-i444", "AV1", "yuv444p", "ivf", []),
    ("h264", "H264", "yuv420p", "h264", [
        "-c:v", "libx264", "-profile:v", "baseline", "-preset", "ultrafast", "-tune", "zerolatency",
        "-crf", "12", "-x264-params", "aud=1:repeat-headers=1:scenecut=0",
    ]),
    ("hevc", "H265", "yuv420p", "hevc", [
        "-c:v", "libx265", "-profile:v", "main", "-preset", "ultrafast", "-tune", "zerolatency",
        "-crf", "12", "-x265-params", "aud=1:repeat-headers=1:scenecut=0:pools=none:frame-threads=1",
    ]),
)


def run(command, cwd=None):
    return subprocess.check_output(command, cwd=cwd)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def synthetic(i444):
    def value(plane, frame, x, y):
        if 40 <= x < 56 and 28 <= y < 44:
            return ((45, 128, 128), (205, 90, 160))[frame][plane]
        if plane == 0:
            return 128
        if i444 and x & 1:
            return (128, 182, 74)[plane]
        return (128, 74, 182)[plane]

    sub = 1 if i444 else 2
    return bytes(
        value(plane, frame, x, y)
        for frame in range(2)
        for plane, step in enumerate((1, sub, sub))
        for y in range(0, HEIGHT, step)
        for x in range(0, WIDTH, step)
    )


def encode_command(codec, fmt, output, args):
    if codec == "AV1":
        i444 = fmt == "yuv444p"
        return [
            "aomenc", f"--{'i444' if i444 else 'i420'}", f"--profile={int(i444)}", "--ivf",
            f"--width={WIDTH}", f"--height={HEIGHT}", "--fps=30/1", "--passes=1", "--limit=2",
            "--threads=1", "--cpu-used=8", "--lag-in-frames=0", "--auto-alt-ref=0", "--end-usage=q",
            "--cq-level=0", "--lossless=1", "--kf-min-dist=30", "--kf-max-dist=30", "--debug",
            "--color-primaries=bt601", "--transfer-characteristics=bt601", "--matrix-coefficients=bt601",
            "-o", output, "sample.yuv",
        ]
    return [
        "ffmpeg", "-v", "error", "-f", "rawvideo", "-pixel_format", fmt, "-video_size", f"{WIDTH}x{HEIGHT}",
        "-framerate", "30", "-i", "sample.yuv", "-an", "-threads", "1", "-g", "30", "-bf", "0",
        "-color_range", "tv", "-colorspace", "smpte170m", "-color_primaries", "smpte170m", "-color_trc", "smpte170m",
        *args, "-f", output.rsplit(".", 1)[1], output,
    ]


def packet_ranges(data, encapsulation, packets):
    if encapsulation != "ivf":
        return [(int(packet["pos"]), int(packet["size"])) for packet in packets]
    assert data[:4] == b"DKIF" and struct.unpack_from("<H", data, 6)[0] == 32
    offset = 32
    ranges = []
    while offset < len(data):
        size = struct.unpack_from("<I", data, offset)[0]
        offset += 12
        ranges.append((offset, size))
        offset += size
    assert offset == len(data)
    return ranges


def sample_stream(cwd, codec, fmt, encapsulation, args):
    container = f"sample.{encapsulation}"
    (cwd / container).unlink(missing_ok=True)
    (cwd / "sample.yuv").write_bytes(synthetic(fmt == "yuv444p"))
    encode = encode_command(codec, fmt, container, args)
    run(encode, cwd)
    inspect = [
        "ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries",
        "stream=profile,pix_fmt,width,height:packet=pos,size,flags", "-of", "json", container,
    ]
    inspected = json.loads(run(inspect, cwd))
    stream, = inspected["streams"]
    assert (stream["width"], stream["height"], stream["pix_fmt"]) == (WIDTH, HEIGHT, fmt), stream
    assert ["K" in packet["flags"] for packet in inspected["packets"]] == [True, False], inspected
    encoded = (cwd / container).read_bytes()
    ranges = packet_ranges(encoded, encapsulation, inspected["packets"])
    assert len(ranges) == 2 and all(offset + size <= len(encoded) for offset, size in ranges)

    decode = [
        "ffmpeg", "-v", "error", "-threads", "1", "-i", container, "-filter_threads", "1", "-vf",
        "scale=flags=bilinear:in_color_matrix=bt601:in_range=tv:out_range=pc,format=rgba", "-f", "rawvideo", "-",
    ]
    rgba = run(decode, cwd)
    assert len(rgba) == WIDTH * HEIGHT * 4 * 2
    packets = []
    for frame, (offset, size) in enumerate(ranges):
        data = encoded[offset:offset + size]
        frame_start = frame * WIDTH * HEIGHT * 4
        pixels = {}
        for sample, (x, y) in SAMPLES.items():
            start = frame_start + (y * WIDTH + x) * 4
            pixels[sample] = list(rgba[start:start + 4])
        packets.append({
            "key": frame == 0, "offset": offset, "size": size, "sha256": digest(data),
            "data": base64.b64encode(data).decode("ascii"), "rgba": pixels,
        })
    assert packets[1]["rgba"]["patch"][0] - packets[0]["rgba"]["patch"][0] >= 64, packets
    if fmt == "yuv444p":
        for packet in packets:
            assert packet["rgba"]["detailEven"][0] - packet["rgba"]["detailOdd"][0] >= 64, packet
    return {
        "codec": codec, "profile": stream["profile"], "pixelFormat": fmt,
        "container": encapsulation, "containerSha256": digest(encoded),
        "encode": encode, "inspect": inspect, "referenceDecode": decode, "packets": packets,
    }


def make_vectors(destination):
    destination.mkdir(parents=True, exist_ok=True)
    versions = {
        tool: run([tool, "-version"]).decode().splitlines()[0] for tool in ("ffmpeg", "ffprobe")
    }
    for library in ("vpx", "aom", "x264", "x265"):
        versions[library] = run(["pkg-config", "--modversion", library]).decode().strip()
    with tempfile.TemporaryDirectory(prefix="tcdesk-codec-vectors-") as temp:
        streams = {
            name: sample_stream(Path(temp), codec, fmt, container, args)
            for name, codec, fmt, container, args in STREAMS
        }
    data = {
        "width": WIDTH, "height": HEIGHT, "sampleCoordinates": SAMPLES,
        "rgbChannelTolerance": 6, "versions": versions, "streams": streams,
    }
    (destination / "streams.json").write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    (destination / "probes.ts").write_text(
        "// Generated by codecs/make_vectors.py\n"
        f"export const probeWidth = {WIDTH};\n"
        f"export const probeHeight = {HEIGHT};\n"
        f"export const vp9I444KeyFrame = '{streams['vp9-i444']['packets'][0]['data']}';\n"
        f"export const av1I444KeyFrame = '{streams['av1-i444']['packets'][0]['data']}';\n",
        encoding="utf-8",
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, nargs="?", default=Path(__file__).with_name("vectors"))
    make_vectors(parser.parse_args().output)
