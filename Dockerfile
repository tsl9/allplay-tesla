ARG BASE_IMAGE=ubuntu:24.04
FROM ${BASE_IMAGE}
RUN apt-get -o Acquire::Retries=2 update && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        g++ cmake make pkg-config openssl \
        libssl-dev libbluetooth-dev libdbus-1-dev dbus-daemon libavformat-dev \
        libexpat1-dev libcurl4-openssl-dev libavcodec-dev libavutil-dev libswscale-dev libswresample-dev \
        libva-dev libasound2-dev libopus-dev libcairo2-dev libx11-dev \
        libxrender-dev libxcomposite-dev libxdamage1 xauth xvfb xdotool \
        python3 fonts-dejavu-core \
    && rm -rf /var/lib/apt/lists/*
