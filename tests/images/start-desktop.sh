#!/bin/sh
# The X server, Xfce on it, a VNC server for it (port 5900, no password:
# the address is the host's alone), and JupyterLab for a browser to open.
export DISPLAY=:0
Xvfb :0 -screen 0 "${GEOMETRY:-1600x900}x24" &
sleep 1
dbus-launch --exit-with-session startxfce4 &
x11vnc -display :0 -forever -shared -nopw -quiet &
jupyter lab --no-browser --ip 127.0.0.1 --port 8888 --IdentityProvider.token= &
exec sleep infinity
