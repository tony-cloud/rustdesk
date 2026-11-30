use super::config::{Profile, VideoMode};
use hbb_common::{anyhow::Context, bail, libc, log, ResultType};
use jpeg_decoder::{ColorTransform, Decoder, PixelFormat};
use scrap::{Frame, PixelBuffer, Pixfmt, TraitCapturer};
use std::{
    fs::File,
    io, mem,
    os::fd::{BorrowedFd, RawFd},
    ptr::{self, NonNull},
    slice, thread,
    time::{Duration, Instant},
};
use v4l::{
    buffer::Type,
    capability::Flags,
    format::{Colorspace, FieldOrder, Quantization},
    frameinterval::FrameIntervalEnum,
    framesize::FrameSizeEnum,
    v4l2::{self, vidioc},
    v4l_sys::{
        v4l2_buffer, v4l2_capability, v4l2_format, v4l2_frmivaltypes_V4L2_FRMIVAL_TYPE_CONTINUOUS,
        v4l2_pix_format, v4l2_requestbuffers, V4L2_BUF_FLAG_ERROR, V4L2_PIX_FMT_PRIV_MAGIC,
    },
    video::{capture::Parameters, Capture},
    Device, FourCC, Fraction, FrameInterval, Memory,
};

const CAPTURE: u32 = Type::VideoCapture as u32;
const MMAP: u32 = Memory::Mmap as u32;
const MJPG: FourCC = FourCC { repr: *b"MJPG" };
const YUYV: FourCC = FourCC { repr: *b"YUYV" };
const NV12: FourCC = FourCC { repr: *b"NV12" };
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
const BUFFER_COUNT: u32 = 3;
const MAX_WAIT: Duration = Duration::from_millis(250);
const MAX_DEVICE_LOCK_WAIT: Duration = Duration::from_millis(1250);

pub(super) struct Capturer {
    format: CaptureFormat,
    rgba: Vec<u8>,
    buffers: Vec<MappedBuffer>,
    fd: RawFd,
    _device: Device,
}

impl Capturer {
    pub(super) fn open(profile: &Profile) -> ResultType<Self> {
        let selected = profile.select_video()?;
        let device = Device::with_path(&selected.node).with_context(|| {
            format!(
                "Opening selected KVM video device {:?}",
                profile.video_device
            )
        })?;
        let fd = device.handle().fd();
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error()).context("Setting KVM video descriptor flags");
        }
        let opened = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
        let opened = File::from(opened).metadata()?;
        selected.verify(&opened)?;
        lock_device(fd)?;
        selected.verify(&opened)?;

        let mut capabilities: v4l2_capability = unsafe { mem::zeroed() };
        ioctl(fd, vidioc::VIDIOC_QUERYCAP, &mut capabilities)
            .context("Reading KVM video capabilities")?;
        let all = Flags::from(capabilities.capabilities);
        let caps = if all.contains(Flags::DEVICE_CAPS) {
            Flags::from(capabilities.device_caps)
        } else {
            all
        };
        if !caps.contains(Flags::VIDEO_CAPTURE | Flags::STREAMING) {
            bail!("Selected KVM video node lacks single-planar streaming capture ({caps})");
        }

        let mode = select_mode(&device, profile.video_mode.as_ref())?;
        let mut raw_format: v4l2_format = unsafe { mem::zeroed() };
        raw_format.type_ = CAPTURE;
        raw_format.fmt.pix = v4l2_pix_format {
            width: mode.width,
            height: mode.height,
            pixelformat: mode.fourcc.into(),
            priv_: V4L2_PIX_FMT_PRIV_MAGIC,
            ..unsafe { mem::zeroed() }
        };
        ioctl(fd, vidioc::VIDIOC_S_FMT, &mut raw_format).context("Setting KVM video format")?;
        let interval = device
            .set_params(&Parameters::new(mode.interval))
            .context("Setting KVM video frame interval")?
            .interval;
        let mut raw_format: v4l2_format = unsafe { mem::zeroed() };
        raw_format.type_ = CAPTURE;
        ioctl(fd, vidioc::VIDIOC_G_FMT, &mut raw_format)
            .context("Reading negotiated KVM video format")?;
        let mut pix = unsafe { raw_format.fmt.pix };
        let fourcc = FourCC::from(pix.pixelformat);
        let encoding = if pix.priv_ == V4L2_PIX_FMT_PRIV_MAGIC {
            unsafe { pix.__bindgen_anon_1.ycbcr_enc }
        } else {
            pix.quantization = 0;
            pix.xfer_func = 0;
            0
        };
        let actual = || {
            format!(
                "{fourcc} {}x{} at interval {interval}, stride {}, size {}, field {}, colorspace {}, encoding {encoding}, quantization {}, transfer {}",
                pix.width, pix.height, pix.bytesperline, pix.sizeimage, pix.field,
                pix.colorspace, pix.quantization, pix.xfer_func
            )
        };
        if (fourcc, pix.width, pix.height) != (mode.fourcc, mode.width, mode.height)
            || !valid_interval(interval)
            || compare_intervals(interval, mode.interval) != std::cmp::Ordering::Equal
        {
            bail!(
                "KVM video requested {} {}x{} at interval {} but negotiated {}",
                mode.fourcc,
                mode.width,
                mode.height,
                mode.interval,
                actual()
            );
        }
        let format = CaptureFormat::new(pix, encoding).with_context(|| actual())?;
        let mut rgba = Vec::new();
        rgba.try_reserve_exact(format.rgba_len)?;
        rgba.resize(format.rgba_len, 0);

        let buffers = map_buffers(fd, format.size)?;
        let mut typ = CAPTURE;
        ioctl(fd, vidioc::VIDIOC_STREAMON, &mut typ).context("Starting KVM video stream")?;
        log::info!("KVM video negotiated {}", actual());
        Ok(Self {
            format,
            rgba,
            buffers,
            fd,
            _device: device,
        })
    }

    pub(super) fn width(&self) -> u32 {
        self.format.width as u32
    }

    pub(super) fn height(&self) -> u32 {
        self.format.height as u32
    }
}

fn lock_device(fd: RawFd) -> ResultType<()> {
    let deadline = Instant::now() + MAX_DEVICE_LOCK_WAIT;
    loop {
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || error.kind() != io::ErrorKind::WouldBlock {
            return Err(error).context("Locking selected KVM video device");
        }
        thread::sleep(remaining.min(Duration::from_millis(25)));
    }
}

impl TraitCapturer for Capturer {
    fn frame(&mut self, timeout: Duration) -> io::Result<Frame<'_>> {
        wait_for_frame(self.fd, timeout.min(MAX_WAIT))?;
        let mut buffer = buffer_desc(0);
        match ioctl(self.fd, vidioc::VIDIOC_DQBUF, &mut buffer) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            Err(err) => return Err(err),
        }
        let mapped = self
            .buffers
            .get(buffer.index as usize)
            .ok_or_else(|| invalid_data("KVM video dequeued an invalid buffer index"))?;
        let len = buffer.bytesused as usize;
        let converted = if buffer.flags & V4L2_BUF_FLAG_ERROR != 0 {
            Err(invalid_data("KVM video driver reported a damaged frame"))
        } else if len > mapped.len || len > self.format.size {
            Err(invalid_data(
                "KVM video frame exceeds its negotiated buffer",
            ))
        } else {
            // The driver relinquishes this buffer from DQBUF until QBUF below.
            let bytes = unsafe { slice::from_raw_parts(mapped.ptr.as_ptr(), len) };
            self.format.convert(bytes, &mut self.rgba)
        };
        let queued = ioctl(self.fd, vidioc::VIDIOC_QBUF, &mut buffer_desc(buffer.index));
        queued?;
        converted?;
        Ok(Frame::PixelBuffer(PixelBuffer::new(
            &self.rgba,
            Pixfmt::RGBA,
            self.format.width,
            self.format.height,
        )))
    }

    #[cfg(feature = "vram")]
    fn device(&self) -> scrap::AdapterDevice {
        scrap::AdapterDevice::default()
    }

    #[cfg(feature = "vram")]
    fn set_output_texture(&mut self, _texture: bool) {}
}

impl Drop for Capturer {
    fn drop(&mut self) {
        let mut typ = CAPTURE;
        if let Err(err) = ioctl(self.fd, vidioc::VIDIOC_STREAMOFF, &mut typ) {
            log::trace!("Stopping KVM video stream: {err}");
        }
    }
}

struct Mode {
    fourcc: FourCC,
    width: u32,
    height: u32,
    interval: Fraction,
}

fn select_mode(device: &Device, requested: Option<&VideoMode>) -> ResultType<Mode> {
    let formats = device
        .enum_formats()
        .context("Enumerating KVM video formats")?;
    for fourcc in [MJPG, YUYV, NV12] {
        if requested.is_some_and(|mode| mode.fourcc.as_bytes() != fourcc.repr)
            || !formats.iter().any(|format| format.fourcc == fourcc)
        {
            continue;
        }
        for size in device
            .enum_framesizes(fourcc)
            .with_context(|| format!("Enumerating KVM {fourcc} sizes"))?
        {
            let (width, height) = match size.size {
                FrameSizeEnum::Discrete(size) => (size.width, size.height),
                FrameSizeEnum::Stepwise(size) => {
                    if let Some(mode) = requested {
                        if !supports_dimension(
                            mode.width,
                            size.min_width,
                            size.max_width,
                            size.step_width,
                        ) || !supports_dimension(
                            mode.height,
                            size.min_height,
                            size.max_height,
                            size.step_height,
                        ) {
                            continue;
                        }
                        (mode.width, mode.height)
                    } else {
                        (size.min_width, size.min_height)
                    }
                }
            };
            if requested.is_some_and(|mode| (mode.width, mode.height) != (width, height))
                || packed_len(width, height, fourcc).is_none()
            {
                continue;
            }
            let intervals = device
                .enum_frameintervals(fourcc, width, height)
                .with_context(|| format!("Enumerating KVM {fourcc} {width}x{height} intervals"))?;
            if let Some(interval) = intervals
                .into_iter()
                .find_map(|entry| select_interval(entry, requested.map(|mode| mode.fps)))
            {
                return Ok(Mode {
                    fourcc,
                    width,
                    height,
                    interval,
                });
            }
        }
    }
    if let Some(mode) = requested {
        bail!(
            "Selected KVM video node does not advertise usable {} {}x{} at {} fps",
            mode.fourcc,
            mode.width,
            mode.height,
            mode.fps
        );
    }
    bail!("Selected KVM video node has no usable MJPG, YUYV or NV12 mode")
}

fn supports_dimension(value: u32, min: u32, max: u32, step: u32) -> bool {
    step != 0 && (min..=max).contains(&value) && (value - min) % step == 0
}

fn valid_interval(interval: Fraction) -> bool {
    interval.numerator != 0 && interval.denominator != 0
}

fn compare_intervals(a: Fraction, b: Fraction) -> std::cmp::Ordering {
    (u64::from(a.numerator) * u64::from(b.denominator))
        .cmp(&(u64::from(b.numerator) * u64::from(a.denominator)))
}

fn select_interval(entry: FrameInterval, fps: Option<u32>) -> Option<Fraction> {
    match entry.interval {
        FrameIntervalEnum::Discrete(value) => (valid_interval(value)
            && fps.map_or(true, |fps| {
                compare_intervals(value, Fraction::new(1, fps)).is_eq()
            }))
        .then_some(value),
        FrameIntervalEnum::Stepwise(range) => {
            let Some(fps) = fps else {
                return valid_interval(range.min).then_some(range.min);
            };
            let value = Fraction::new(1, fps);
            if !valid_interval(value)
                || !valid_interval(range.min)
                || !valid_interval(range.max)
                || compare_intervals(value, range.min).is_lt()
                || compare_intervals(value, range.max).is_gt()
            {
                return None;
            }
            if entry.typ == v4l2_frmivaltypes_V4L2_FRMIVAL_TYPE_CONTINUOUS
                || compare_intervals(value, range.min).is_eq()
            {
                return Some(value);
            }
            if !valid_interval(range.step) {
                return None;
            }
            let delta = u128::from(range.min.denominator)
                - u128::from(range.min.numerator) * u128::from(fps);
            let steps_num = delta * u128::from(range.step.denominator);
            let steps_den = u128::from(fps)
                * u128::from(range.min.denominator)
                * u128::from(range.step.numerator);
            (steps_num % steps_den == 0).then_some(value)
        }
    }
}

fn ioctl<T>(fd: RawFd, request: vidioc::_IOC_TYPE, arg: &mut T) -> io::Result<()> {
    unsafe { v4l2::ioctl(fd, request, (arg as *mut T).cast()) }
}

fn buffer_desc(index: u32) -> v4l2_buffer {
    v4l2_buffer {
        index,
        type_: CAPTURE,
        memory: MMAP,
        ..unsafe { mem::zeroed() }
    }
}

struct MappedBuffer {
    ptr: NonNull<u8>,
    len: usize,
}

impl Drop for MappedBuffer {
    fn drop(&mut self) {
        if let Err(err) = unsafe { v4l2::munmap(self.ptr.as_ptr().cast(), self.len) } {
            log::trace!("Unmapping KVM video buffer: {err}");
        }
    }
}

fn map_buffers(fd: RawFd, size: usize) -> io::Result<Vec<MappedBuffer>> {
    let mut request = v4l2_requestbuffers {
        count: BUFFER_COUNT,
        type_: CAPTURE,
        memory: MMAP,
        ..unsafe { mem::zeroed() }
    };
    ioctl(fd, vidioc::VIDIOC_REQBUFS, &mut request)?;
    if !(1..=BUFFER_COUNT).contains(&request.count) {
        return Err(invalid_data(format!(
            "KVM video driver allocated {} buffers",
            request.count
        )));
    }
    let mut mapped = Vec::new();
    for index in 0..request.count {
        let mut buffer = buffer_desc(index);
        ioctl(fd, vidioc::VIDIOC_QUERYBUF, &mut buffer)?;
        let len = buffer.length as usize;
        if !(size..=MAX_FRAME_BYTES).contains(&len) {
            return Err(invalid_data(format!(
                "KVM video mapping size {len} cannot hold negotiated size {size}"
            )));
        }
        let offset = libc::off_t::try_from(unsafe { buffer.m.offset })
            .map_err(|_| invalid_data("KVM video mapping offset is out of range"))?;
        let addr = unsafe {
            v4l2::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                offset,
            )?
        };
        let Some(ptr) = NonNull::new(addr.cast()) else {
            unsafe { v4l2::munmap(addr, len)? };
            return Err(invalid_data("KVM video mapped a buffer at address zero"));
        };
        mapped.push(MappedBuffer { ptr, len });
        ioctl(fd, vidioc::VIDIOC_QBUF, &mut buffer_desc(index))?;
    }
    Ok(mapped)
}

fn wait_for_frame(fd: RawFd, timeout: Duration) -> io::Result<()> {
    let start = Instant::now();
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let remaining = timeout.saturating_sub(start.elapsed());
        let milliseconds = remaining.as_nanos().div_ceil(1_000_000) as i32;
        let status = unsafe { libc::poll(&mut pollfd, 1, milliseconds) };
        if status == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        if status > 0 {
            if pollfd.revents & (libc::POLLHUP | libc::POLLNVAL | libc::POLLERR) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    format!(
                        "KVM video stream failed (poll events {:#x})",
                        pollfd.revents
                    ),
                ));
            }
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
        if start.elapsed() >= timeout {
            return Err(io::ErrorKind::WouldBlock.into());
        }
    }
}

struct CaptureFormat {
    width: usize,
    height: usize,
    size: usize,
    stride: usize,
    min_bytes: usize,
    rgba_len: usize,
    fourcc: FourCC,
    color: YuvToRgb,
}

impl CaptureFormat {
    fn new(pix: v4l2_pix_format, encoding: u32) -> io::Result<Self> {
        if pix.field != FieldOrder::Progressive as u32 {
            return Err(invalid_data(
                "Only progressive KVM video frames are supported",
            ));
        }
        let fourcc = FourCC::from(pix.pixelformat);
        let rgba_len = packed_len(pix.width, pix.height, fourcc)
            .ok_or_else(|| invalid_data("Unsupported KVM video format or geometry"))?;
        let width = pix.width as usize;
        let height = pix.height as usize;
        let size = pix.sizeimage as usize;
        let stride = pix.bytesperline as usize;
        let (row_bytes, rows) = if fourcc == MJPG {
            (1, 1)
        } else if fourcc == YUYV {
            (width * 2, height)
        } else {
            (width, height + height / 2)
        };
        if fourcc != MJPG && stride < row_bytes {
            return Err(invalid_data(
                "KVM video stride is shorter than an active row",
            ));
        }
        let min_bytes = (rows - 1)
            .checked_mul(stride)
            .and_then(|prefix| prefix.checked_add(row_bytes))
            .ok_or_else(|| invalid_data("KVM video stride and height overflow"))?;
        if !(min_bytes..=MAX_FRAME_BYTES).contains(&size) {
            return Err(invalid_data(
                "KVM video image size cannot hold the negotiated layout",
            ));
        }
        let color = YuvToRgb::new(pix, encoding, fourcc == MJPG)?;
        Ok(Self {
            width,
            height,
            size,
            stride,
            min_bytes,
            rgba_len,
            fourcc,
            color,
        })
    }

    fn convert(&self, bytes: &[u8], rgba: &mut [u8]) -> io::Result<()> {
        if bytes.len() < self.min_bytes {
            return Err(invalid_data(format!(
                "Incomplete KVM video frame: {} bytes, need {}",
                bytes.len(),
                self.min_bytes
            )));
        }
        if self.fourcc == MJPG {
            return self.decode_mjpeg(bytes, rgba);
        }
        let row_size = self.width * 4;
        for (y, row) in rgba.chunks_exact_mut(row_size).enumerate() {
            if self.fourcc == YUYV {
                let start = y * self.stride;
                for (pair, dst) in bytes[start..start + self.width * 2]
                    .chunks_exact(4)
                    .zip(row.chunks_exact_mut(8))
                {
                    dst[..4].copy_from_slice(&self.color.pixel(pair[0], pair[1], pair[3]));
                    dst[4..].copy_from_slice(&self.color.pixel(pair[2], pair[1], pair[3]));
                }
            } else {
                let luma = y * self.stride;
                let chroma = (self.height + y / 2) * self.stride;
                for (x, dst) in row.chunks_exact_mut(4).enumerate() {
                    let u = chroma + x / 2 * 2;
                    dst.copy_from_slice(&self.color.pixel(bytes[luma + x], bytes[u], bytes[u + 1]));
                }
            }
        }
        Ok(())
    }

    fn decode_mjpeg(&self, bytes: &[u8], rgba: &mut [u8]) -> io::Result<()> {
        let mut decoder = Decoder::new(bytes);
        decoder.set_max_decoding_buffer_size(self.rgba_len);
        decoder.read_info().map_err(jpeg_error)?;
        let info = decoder
            .info()
            .ok_or_else(|| invalid_data("KVM JPEG has no dimensions"))?;
        if (usize::from(info.width), usize::from(info.height)) != (self.width, self.height) {
            return Err(invalid_data(format!(
                "KVM JPEG dimensions changed to {}x{} from {}x{}",
                info.width, info.height, self.width, self.height
            )));
        }
        if !matches!(info.pixel_format, PixelFormat::RGB24 | PixelFormat::L8) {
            return Err(invalid_data("Unsupported KVM JPEG pixel format"));
        }
        let override_color =
            self.color != YuvToRgb::default_jpeg() && info.pixel_format == PixelFormat::RGB24;
        if override_color {
            decoder.set_color_transform(ColorTransform::None);
        }
        let decoded = decoder.decode().map_err(jpeg_error)?;
        if decoded.len() != self.width * self.height * info.pixel_format.pixel_bytes() {
            return Err(invalid_data("Incomplete decoded KVM JPEG"));
        }
        if info.pixel_format == PixelFormat::L8 {
            for (&gray, dst) in decoded.iter().zip(rgba.chunks_exact_mut(4)) {
                dst.copy_from_slice(&self.color.pixel(gray, 128, 128));
            }
        } else if override_color {
            // Unconverted JPEG scanlines store one run of samples per component.
            for (src, dst) in decoded
                .chunks_exact(self.width * 3)
                .zip(rgba.chunks_exact_mut(self.width * 4))
            {
                for (x, pixel) in dst.chunks_exact_mut(4).enumerate() {
                    pixel.copy_from_slice(&self.color.pixel(
                        src[x],
                        src[self.width + x],
                        src[2 * self.width + x],
                    ));
                }
            }
        } else {
            for (src, dst) in decoded.chunks_exact(3).zip(rgba.chunks_exact_mut(4)) {
                dst[..3].copy_from_slice(src);
                dst[3] = 255;
            }
        }
        Ok(())
    }
}

fn packed_len(width: u32, height: u32, fourcc: FourCC) -> Option<usize> {
    if width == 0
        || height == 0
        || (fourcc != MJPG && width % 2 != 0)
        || (fourcc == NV12 && height % 2 != 0)
        || ![MJPG, YUYV, NV12].contains(&fourcc)
    {
        return None;
    }
    let len = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    (len <= MAX_FRAME_BYTES).then_some(len)
}

#[derive(PartialEq, Eq)]
struct YuvToRgb {
    black: i32,
    y: i32,
    r_v: i32,
    g_u: i32,
    g_v: i32,
    b_u: i32,
}

impl YuvToRgb {
    fn new(pix: v4l2_pix_format, encoding: u32, jpeg: bool) -> io::Result<Self> {
        let (kr, kb) = match encoding {
            0 => match Colorspace::try_from(pix.colorspace) {
                Ok(Colorspace::Rec709 | Colorspace::DCIP3) => (0.2126, 0.0722),
                Ok(Colorspace::Rec2020) => (0.2627, 0.0593),
                Ok(Colorspace::SMPTE240M) => (0.2122, 0.0865),
                Ok(_) => (0.299, 0.114),
                Err(_) => return Err(invalid_data("Unsupported KVM video color space")),
            },
            1 | 3 | 5 => (0.299, 0.114),
            2 | 4 => (0.2126, 0.0722),
            6 => (0.2627, 0.0593),
            8 => (0.2122, 0.0865),
            _ => return Err(invalid_data("Unsupported KVM video YCbCr encoding")),
        };
        let full = match Quantization::try_from(pix.quantization) {
            Ok(Quantization::Default) => jpeg || pix.colorspace == Colorspace::JPEG as u32,
            Ok(Quantization::FullRange) => true,
            Ok(Quantization::LimitedRange) => false,
            Err(_) => return Err(invalid_data("Unsupported KVM video quantization")),
        };
        Ok(Self::coefficients(kr, kb, full))
    }

    fn default_jpeg() -> Self {
        Self::coefficients(0.299, 0.114, true)
    }

    fn coefficients(kr: f64, kb: f64, full: bool) -> Self {
        let kg = 1.0 - kr - kb;
        let (black, y, uv) = if full {
            (0, 1.0, 1.0)
        } else {
            (16, 255.0 / 219.0, 255.0 / 224.0)
        };
        let fixed = |value: f64| (value * 16384.0).round() as i32;
        let r_v = 2.0 * (1.0 - kr) * uv;
        let b_u = 2.0 * (1.0 - kb) * uv;
        Self {
            black,
            y: fixed(y),
            r_v: fixed(r_v),
            g_u: fixed(b_u * kb / kg),
            g_v: fixed(r_v * kr / kg),
            b_u: fixed(b_u),
        }
    }

    fn pixel(&self, y: u8, u: u8, v: u8) -> [u8; 4] {
        let luma = (i32::from(y) - self.black) * self.y + 8192;
        let cb = i32::from(u) - 128;
        let cr = i32::from(v) - 128;
        let channel = |value: i32| (value >> 14).clamp(0, 255) as u8;
        [
            channel(luma + self.r_v * cr),
            channel(luma - self.g_u * cb - self.g_v * cr),
            channel(luma + self.b_u * cb),
            255,
        ]
    }
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn jpeg_error(error: jpeg_decoder::Error) -> io::Error {
    invalid_data(format!("Invalid KVM JPEG frame: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(
        fourcc: FourCC,
        stride: u32,
        size: u32,
        quantization: Quantization,
    ) -> v4l2_pix_format {
        v4l2_pix_format {
            width: 2,
            height: 2,
            pixelformat: fourcc.into(),
            field: FieldOrder::Progressive as u32,
            bytesperline: stride,
            sizeimage: size,
            quantization: quantization as u32,
            ..unsafe { mem::zeroed() }
        }
    }

    #[test]
    fn yuyv_uses_negotiated_matrix_range_and_stride() {
        let pix = format(YUYV, 6, 12, Quantization::FullRange);
        let capture = CaptureFormat::new(pix, 2).unwrap();
        let mut rgba = [0; 16];
        capture
            .convert(&[128, 128, 0, 178, 1, 2, 32, 128, 255, 128], &mut rgba)
            .unwrap();
        assert_eq!(
            rgba,
            [207, 105, 128, 255, 79, 0, 0, 255, 32, 32, 32, 255, 255, 255, 255, 255]
        );
    }

    #[test]
    fn nv12_uses_the_padded_luma_plane_and_requires_complete_chroma() {
        let pix = format(NV12, 4, 12, Quantization::LimitedRange);
        let capture = CaptureFormat::new(pix, 1).unwrap();
        let bytes = [16, 235, 1, 2, 235, 16, 3, 4, 128, 128];
        let mut rgba = [0; 16];
        capture.convert(&bytes, &mut rgba).unwrap();
        assert_eq!(
            rgba,
            [0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 255]
        );
        assert_eq!(
            capture.convert(&bytes[..9], &mut rgba).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn mjpeg_rejects_changed_dimensions_before_decoding() {
        let pix = format(MJPG, 0, 32, Quantization::Default);
        let capture = CaptureFormat::new(pix, 0).unwrap();
        let header = [0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0, 1, 0, 4, 1, 1, 0x11, 0];
        let err = capture.convert(&header, &mut [0; 16]).unwrap_err();
        assert!(err.to_string().contains("dimensions changed to 4x1"));
    }
}
