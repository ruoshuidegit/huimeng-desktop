# Third-Party Notices

This desktop application may optionally download and run third-party open-source models and libraries locally. Their respective licenses are reproduced below.

## MRX Audio Source Separation Model (`mrx.int8.onnx`)

- **Model**: Cocktail Fork / MRX 3-stem separation (`dialogue`, `effects`, `music`), INT8 quantized ONNX export (`mrx.int8.onnx`)
- **SHA256**: `d876c92d224f5d8cd2207d528b23369da895a6de71fb24132416fcb16f9f8424`
- **Distribution**: Bundled inside the desktop application resources (`models/mrx.int8.onnx`) under the MIT License.
- **License**: MIT License

```text
MIT License

Copyright (c) 2023 Mitsubishi Electric Research Laboratories (MERL)

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## FFmpeg & FFprobe (9.1)

- **Components**: Static `ffmpeg` and `ffprobe` executables (9.1, GPL-enabled build with `libx264`, `aac`, `libmp3lame`, `libopus`, etc.)
- **Invocation**: Distributed as separate executables inside the application bundle (`bin/ffmpeg`, `bin/ffprobe` on macOS; `bin/ffmpeg.exe`, `bin/ffprobe.exe` on Windows) and invoked exclusively as standalone subprocesses (not linked into the Rust binary).
- **License**: GNU General Public License v3.0 (GPLv3) — https://www.gnu.org/licenses/gpl-3.0.html
- **Upstream Build Sources**:
  - Windows x64: `FFmpeg-Builds` (`ffmpeg-n9.1-latest-win64-gpl-9.1.zip`) — https://github.com/FFmpeg-Builds/FFmpeg-Builds
  - macOS ARM64 / x86_64: Martin Riedl FFmpeg Build Server (9.1 static builds) — https://ffmpeg.martin-riedl.de/
- **Corresponding Source Code**: Official FFmpeg source archives are available at https://ffmpeg.org/download.html
