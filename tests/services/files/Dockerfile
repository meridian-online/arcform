# The FTP and SFTP servers arc's live tests read and write: one image, run once as each.
# scripts/test-services.sh builds it and passes the user, password and ports.
ARG BASE
FROM ${BASE}
RUN apk add --no-cache openssh-server pure-ftpd
COPY entrypoint.sh /entrypoint.sh
ENTRYPOINT ["/bin/sh", "/entrypoint.sh"]
