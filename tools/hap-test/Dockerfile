# The HomeKit test controller: aiohomekit (an independent HomeKit implementation) plus FFmpeg to check media.
FROM python:3.12-slim
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends ffmpeg >/dev/null && rm -rf /var/lib/apt/lists/*
RUN pip install -q --no-cache-dir aiohomekit cryptography h2
WORKDIR /work
COPY hapctl.py /hapctl.py
ENTRYPOINT ["python", "/hapctl.py"]
