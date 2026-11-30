ARG TOOLCHAIN
FROM ${TOOLCHAIN}
USER root
COPY --chmod=0755 packaging/hgl-builder-step /usr/local/bin/hgl-builder-step
# Empty named volumes take ownership and initial contents from these directories.
RUN install -d -o ubuntu -g ubuntu -m 0700 /work/home /work/builder \
    && install -d -m 0700 /etc/hgl-builder /var/lib/hgl-builder
USER ubuntu
CMD ["hgl-ai", "builder", "run"]
