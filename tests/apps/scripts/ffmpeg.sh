# ffmpeg makes a clip (a test pattern and a tone), transcodes it to H.264
# and AAC in MP4, and probes the result. One thread, so the encoding is
# the same on any CPU count.
cd /tmp
ffmpeg -v error -f lavfi -i testsrc=size=128x96:rate=10:duration=2 \
  -f lavfi -i sine=frequency=440:duration=2 -c:v ffv1 -c:a pcm_s16le in.mkv
ffmpeg -v error -threads 1 -i in.mkv -c:v libx264 -preset veryfast -threads 1 \
  -c:a aac -fflags +bitexact -flags +bitexact out.mp4
ffprobe -v error -show_entries stream=codec_name,width,height,nb_frames -of csv=p=0 out.mp4
md5sum out.mp4 | cut -c1-32
