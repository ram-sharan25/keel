#!/bin/sh
# The same program as repaint.js, for a machine without Node.
printf '\033[?1049hFIRST\n'
last=$(stty size)
trap 'now=$(stty size); if [ "$now" != "$last" ]; then last=$now; printf "REDRAWN %s\n" "${now#* }"; fi' WINCH
while true; do sleep 0.02; done
