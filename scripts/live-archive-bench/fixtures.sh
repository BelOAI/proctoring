#!/usr/bin/env bash
set -euo pipefail
# Thirty seconds of low-entropy motion and an intermittent tone. Same bytes
# on every replay, independent keys, registrations and validation per object.
cd "$1"
for stream in display camera microphone; do
  case $stream in
    display) input='color=c=navy:s=320x180:r=2,drawgrid=w=80:h=60:t=2:c=white,scroll=horizontal=0.0125' ;;
    camera) input='color=c=darkgreen:s=160x90:r=4,drawbox=x=20:y=10:w=48:h=40:t=fill:c=yellow,scroll=vertical=0.02' ;;
    microphone) input='aevalsrc=if(lt(mod(t\,5)\,0.15)\,0.1*sin(2*PI*440*t)\,0):s=48000' ;;
  esac
  codec=(-c:v libx264 -pix_fmt yuv420p -profile:v baseline -bf 0 -g 240 -crf 32 -threads 1)
  if [[ $stream == microphone ]]; then codec=(-c:a aac -b:a 24k); fi
  ffmpeg -nostdin -v error -f lavfi -i "$input" -t 30 "${codec[@]}" \
    -movflags +frag_keyframe+empty_moov+default_base_moof "$stream.mp4"
  ffprobe -v error -show_entries stream=duration,codec_name,width,height,sample_rate \
    -of json "$stream.mp4" > "$stream.probe.json"
done
