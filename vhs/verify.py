"""Validate a newly recorded GIF and the README image reference."""
import json
from pathlib import Path
import subprocess
import sys


def verify(path):
    metadata = json.loads(subprocess.check_output([
        "ffprobe", "-v", "error", "-count_frames", "-select_streams", "v:0",
        "-show_entries", "stream=codec_name,width,height,nb_read_frames:format=duration,size",
        "-of", "json", str(path),
    ]))
    stream, = metadata["streams"]
    assert stream["codec_name"] == "gif", stream
    assert (stream["width"], stream["height"]) == (960, 540), stream
    assert int(stream["nb_read_frames"]) > 20, stream
    assert 10 <= float(metadata["format"]["duration"]) <= 90, metadata
    assert 0 < path.stat().st_size <= 5_000_000, metadata
    hashes = subprocess.check_output([
        "ffmpeg", "-v", "error", "-i", str(path), "-map", "0:v:0",
        "-pix_fmt", "rgba", "-f", "framemd5", "-",
    ], text=True)
    distinct = {line.rsplit(",", 1)[-1].strip()
                for line in hashes.splitlines() if line and not line.startswith("#")}
    assert len(distinct) > 1, "GIF contains no visual animation"
    print(json.dumps(metadata, indent=2))


if __name__ == "__main__":
    verify(Path(sys.argv[1]))
    repo = Path(__file__).resolve().parent.parent
    assert "](vhs/demo.gif)" in (repo / "README.md").read_text(encoding="utf-8")
