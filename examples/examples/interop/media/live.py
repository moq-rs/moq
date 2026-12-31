"""Feed the reference player adapter a paced, looping fragmented MP4 on stdin."""
import os
import runpy
import subprocess

# moqxr's file loop excludes initialization objects (including the catalog).
# Live input enables its periodic independent catalogs. Remux without encoding.
with subprocess.Popen([
    "ffmpeg", "-nostdin", "-v", "error", "-re", "-stream_loop", "-1",
    "-i", os.environ.get("MOQXR_FIXTURE", "/app/fixture.mp4"),
    "-map", "0:v:0", "-c:v", "copy", "-movflags",
    "+frag_keyframe+empty_moov+default_base_moof+separate_moof",
    "-flush_packets", "1", "-f", "mp4", "pipe:1",
], stdout=subprocess.PIPE) as feeder:
    try:
        os.dup2(feeder.stdout.fileno(), 0)
        runpy.run_path("/app/client.py", run_name="__main__")
    finally:
        feeder.terminate()
