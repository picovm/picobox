# The test image: a desktop in one picoVM (Xfce, VS Code, Firefox,
# JupyterLab, LibreOffice Calc) and compilers and runtimes for six
# languages, seen over VNC at the environment's address.
FROM ubuntu:24.04
RUN apt-get update && apt-get install -y --no-install-recommends \
      xvfb x11vnc xfce4 xfce4-terminal wmctrl dbus-x11 adwaita-icon-theme librsvg2-common fonts-dejavu \
      libreoffice-calc python3-pip git gcc libc6-dev sqlite3 ffmpeg curl ca-certificates xz-utils \
    && curl -fsSL -o /tmp/code.deb https://update.code.visualstudio.com/latest/linux-deb-x64/stable \
    && apt-get install -y --no-install-recommends /tmp/code.deb \
    && rm -rf /tmp/code.deb /var/lib/apt/lists/*
RUN curl -fsSL -o /tmp/ff.tar.xz 'https://download.mozilla.org/?product=firefox-latest&os=linux64&lang=en-US' \
    && tar -xf /tmp/ff.tar.xz -C /opt && rm /tmp/ff.tar.xz && ln -s /opt/firefox/firefox /usr/local/bin/firefox \
    && mkdir -p /opt/firefox/distribution \
    && echo '{"policies": {"SkipTermsOfUse": true, "DontCheckDefaultBrowser": true, "DisableTelemetry": true, "OverrideFirstRunPage": ""}}' \
       > /opt/firefox/distribution/policies.json
RUN pip3 install --break-system-packages jupyterlab numpy matplotlib openpyxl \
    && jupyter labextension disable "@jupyterlab/apputils-extension:announcements"
RUN apt-get update && apt-get install -y --no-install-recommends \
      g++ golang-go rustc nodejs openjdk-21-jdk-headless ruby \
    && rm -rf /var/lib/apt/lists/*
COPY start-desktop.sh /usr/local/bin/start-desktop
USER ubuntu
WORKDIR /home/ubuntu
ENTRYPOINT ["start-desktop"]
