FROM gcr.io/oss-fuzz-base/base-builder-rust:latest@sha256:354cda6dc7148d929573b70399280ca2ae7768ddd1cf9b6bca4872e5e361ec2d

# Install system dependencies needed for foundation
RUN apt-get update && apt-get install -y \
    libjpeg-dev libsharpyuv-dev libde265-dev libaom-dev libdav1d-dev \
    pkg-config cmake ninja-build curl sudo

COPY . $SRC/modern-format-boost
WORKDIR $SRC/modern-format-boost

COPY crates/dev/fuzz/oss-fuzz/build.py $SRC/build.py
RUN chmod +x $SRC/build.py
