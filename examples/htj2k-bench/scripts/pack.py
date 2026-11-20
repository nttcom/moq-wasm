"""Encodes a raw yuv422p sequence into HTJ2K frames packed for the browser benchmark.

Usage: pack.py <yuv422p file> <width> <height> <qstep> <output .bin> <frames>

The output is a sequence of [u32 little-endian length][codestream] records.
"""

import struct
import subprocess
import sys
import tempfile
from pathlib import Path


def main() -> None:
    src, width, height, qstep, out, frames = (
        sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), sys.argv[4], sys.argv[5], int(sys.argv[6]))
    tmp = Path(tempfile.mkdtemp())
    frame_bytes = width * height * 2
    total = 0
    with open(src, "rb") as f, open(out, "wb") as o:
        for _ in range(frames):
            (tmp / "frame.yuv").write_bytes(f.read(frame_bytes))
            subprocess.run(
                ["ojph_compress", "-i", str(tmp / "frame.yuv"), "-o", str(tmp / "frame.j2c"),
                 "-dims", f"{{{width},{height}}}", "-num_comps", "3", "-signed", "false,false,false",
                 "-bit_depth", "8,8,8", "-downsamp", "{1,1},{2,1},{2,1}",
                 "-tileparts", "R", "-tlm_marker", "true", "-qstep", qstep],
                check=True, capture_output=True)
            codestream = (tmp / "frame.j2c").read_bytes()
            total += len(codestream)
            o.write(struct.pack("<I", len(codestream)) + codestream)
    print(f"{out}: {total * 8 * 30 / frames / 1e6:.2f} Mbps at 30p")


if __name__ == "__main__":
    main()
