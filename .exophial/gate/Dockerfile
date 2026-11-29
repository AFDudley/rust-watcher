FROM python:3.12-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends git \
    && rm -rf /var/lib/apt/lists/* \
    && pip install --no-cache-dir pre-commit

COPY . /workspace
WORKDIR /workspace

ENTRYPOINT ["/workspace/.exophial/gate/gate-entrypoint.sh"]
