"""Measures HTJ2K bitrate, PSNR and per-resolution prefix sizes of a raw sequence.

Usage: measure.py <yuv422p file> <width> <height> <fps> <frames> <qstep>...

Each frame is encoded with ojph_compress using one tile-part per resolution
(-tileparts R), so the bytes up to tile-part k are what a decoder needs for
the image at 1/2^(levels-k) of the full size.
"""

import re
import struct
import subprocess
import sys
import tempfile
from pathlib import Path


def tile_part_lengths(codestream: bytes) -> tuple[int, list[int]]:
    """Returns the main header length and the length of each tile-part (SOT Psot)."""
    pos = codestream.find(b"\xff\x90")
    header = pos
    parts = []
    while codestream[pos : pos + 2] == b"\xff\x90":
        psot = struct.unpack(">I", codestream[pos + 6 : pos + 10])[0]
        parts.append(psot)
        pos += psot
    return header, parts


def elapsed(output: str) -> float:
    return float(re.search(r"Elapsed time = ([\d.]+)", output).group(1))


def main() -> None:
    src, width, height, fps, frames = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), float(sys.argv[4]), int(sys.argv[5])
    frame_bytes = width * height * 2
    tmp = Path(tempfile.mkdtemp())
    for qstep in sys.argv[6:]:
        prefix = [0] * 6
        total = 0
        encode_s = 0.0
        ref_path, dec_path = tmp / "ref.yuv", tmp / "dec.yuv"
        with open(src, "rb") as f, open(ref_path, "wb") as ref, open(dec_path, "wb") as dec:
            for _ in range(frames):
                frame = f.read(frame_bytes)
                ref.write(frame)
                (tmp / "frame.yuv").write_bytes(frame)
                out = subprocess.run(
                    ["ojph_compress", "-i", str(tmp / "frame.yuv"), "-o", str(tmp / "frame.j2c"),
                     "-dims", f"{{{width},{height}}}", "-num_comps", "3", "-signed", "false,false,false",
                     "-bit_depth", "8,8,8", "-downsamp", "{1,1},{2,1},{2,1}",
                     "-tileparts", "R", "-tlm_marker", "true", "-qstep", qstep],
                    capture_output=True, text=True, check=True).stdout
                encode_s += elapsed(out)
                codestream = (tmp / "frame.j2c").read_bytes()
                total += len(codestream)
                acc, parts = tile_part_lengths(codestream)
                for level, length in enumerate(parts):
                    acc += length
                    prefix[level] += acc
                subprocess.run(["ojph_expand", "-i", str(tmp / "frame.j2c"), "-o", str(tmp / "out.yuv")],
                               capture_output=True, check=True)
                dec.write((tmp / "out.yuv").read_bytes())
        raw = ["-f", "rawvideo", "-pix_fmt", "yuv422p", "-s", f"{width}x{height}"]
        psnr_log = subprocess.run(
            ["ffmpeg", "-hide_banner", *raw, "-i", str(dec_path), *raw, "-i", str(ref_path),
             "-lavfi", "psnr", "-f", "null", "-"], capture_output=True, text=True).stderr
        psnr = re.search(r"average:([\d.inf]+)", psnr_log).group(1)
        mbps = lambda b: b / frames * 8 * fps / 1e6
        print(f"qstep={qstep} full={mbps(total):.0f}Mbps ({total / frames * 8 / width / height:.2f}bpp) "
              f"PSNR={psnr}dB encode={encode_s / frames * 1000:.0f}ms | prefix Mbps: "
              f"1/8={mbps(prefix[2]):.1f} 1/4={mbps(prefix[3]):.1f} 1/2={mbps(prefix[4]):.1f}")


if __name__ == "__main__":
    main()
