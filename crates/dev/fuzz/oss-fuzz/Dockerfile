FROM gcr.io/oss-fuzz-base/base-builder-rust:latest@sha256:c331365fe4b5dd592f12b1401077e66f6cd6bd867f47040a5cdf6206ca2d33ae

# Install system dependencies needed for foundation
RUN apt-get update && apt-get install -y \
    libjpeg-dev libsharpyuv-dev libde265-dev libaom-dev libdav1d-dev \
    pkg-config cmake ninja-build curl sudo

COPY . $SRC/modern-format-boost
WORKDIR $SRC/modern-format-boost

COPY crates/dev/fuzz/oss-fuzz/build.py $SRC/build.py
RUN chmod +x $SRC/build.py
