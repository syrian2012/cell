# Content-equivalent Docker image. Build with:
#   docker build --build-arg PKGS="$(tr '\n' ' ' < packages.txt)" -t nginx-node:bench .
FROM almalinux:9
ARG PKGS
RUN dnf -y upgrade && \
    dnf -y module enable nodejs:22 && \
    dnf -y --setopt=install_weak_deps=False --setopt=tsflags=nodocs install $PKGS && \
    dnf clean all
COPY start.sh /start.sh
CMD ["/start.sh"]
