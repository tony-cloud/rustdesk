# Rockchip MPP on Ubuntu ARM64

The `arm64-rkmpp` TcDesk package uses Rockchip MPP for H.264 and HEVC on supported kernels such as RK3588. The codec probe checks encoding and decoding independently before selecting the backend. The codecs use linear 8-bit NV12 buffers and the same stream formats as other TcDesk builds.

## Build the Debian package

Use a native Ubuntu ARM64 build host with the normal TcDesk Linux build prerequisites, `libdrm-dev`, the ARM64 `flutter-elinux` toolchain used by CI, and the generated native bridge files from the matching build. Bootstrap vcpkg at the baseline in `vcpkg.json`, then run the following from the checkout. [Linux build workflow](../.github/workflows/flutter-build.yml)

```sh
VCPKG_ROOT=/path/to/vcpkg ./res/build-rkmpp.sh
```

This builds `tcdesk-<version>-arm64-rkmpp.deb`. The script caches dependency packages in `target/rkmpp` and builds the tracked client sources and generated bridge files in a temporary source copy. The Rust, Flutter, and packaging outputs stay in that copy until the Debian package is ready. Set `TCDESK_RKMPP_BUILD_DIR` to use a different build directory. The standard Ubuntu ARM64 build uses the default vcpkg feature set and its own installed dependencies.

## Source and licensing

The FFmpeg overlay pins the standard and RKMPP source archives for the owned FFmpeg 7.1.1 fork. It enables FFmpeg's LGPL version 3 configuration for RKMPP. The four Rockchip backports supply the NV15 and NV20 pixel descriptions, the MPP hardware context, and the encoder and decoder implementations. The branch preserves the existing libx264 interpretation of native-endian NV20 and cleans up partially created CPU frames when a transfer fails. The package enables only the H.264 and HEVC RKMPP codecs. [FFmpeg overlay](../res/vcpkg/ffmpeg/portfile.cmake)

The overlay statically links Rockchip MPP 1.3.10 from commit `9b56348cc61393c84662e6d6dd78feae67773a36`. Its Apache 2.0 and MIT license texts and FFmpeg's selected license are packaged under `/usr/share/doc/tcdesk`. The package also carries the version pins, configure settings, and patches under `/usr/share/doc/tcdesk/rkmpp-sources`. [MPP overlay](../res/vcpkg/rockchip-mpp/portfile.cmake) · [MPP source](https://github.com/rockchip-linux/mpp/tree/9b56348cc61393c84662e6d6dd78feae67773a36)

The owned `hwcodec` wrapper pins the named probes, CPU NV12 frame handling and static MPP link code at `fc47b4104bb37de653b4d7134838d3ce7ad67302`. [hwcodec source](https://github.com/tony-cloud/hwcodec/commit/fc47b4104bb37de653b4d7134838d3ce7ad67302)

## Validate on the board

Check that the process running the probe and the session can open the Rockchip media and DMA allocator nodes exposed by the board's kernel. The applicable nodes depend on the board image. Inspect the TcDesk log for the selected `h264_rkmpp` or `hevc_rkmpp` backend. A working probe needs a nonempty key packet for encoding and a CPU NV12 frame decoded from the built-in sample. The probes share TcDesk's hardware check subprocess. A driver call that wedges the subprocess can prevent later probes from running before its watchdog exits.

Run a screen-share session with an independent peer for each codec and direction. Check the first frame on an idle desktop, colors and dimensions, a resolution change, a quality change, and a reconnect. If RKMPP fails during a session, the controller can reopen the decoder in software and request a keyframe. The sender uses VP9 for that screen stream when RKMPP encoding fails. Disconnecting the affected session allows a later session to retry the encoder.

On a Linux ARM64 validation host without Rockchip device nodes, verify that the package launches and can use software video. `readelf -d` on the packaged `librustdesk.so` can confirm there is no shared Rockchip MPP dependency. Hardware encoding and decoding require testing on the board.
