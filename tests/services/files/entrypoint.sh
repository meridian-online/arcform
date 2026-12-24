#!/bin/sh
# Serve $FILES_USER's home folder over FTP or SFTP: `entrypoint.sh ftp` or `... sftp`.
set -eu
adduser -D "$FILES_USER"
echo "$FILES_USER:$FILES_PASSWORD" | chpasswd

case "$1" in
  sftp)
    ssh-keygen -A
    # File transfer only, by password: no shell, no forwarding.
    # PerSourcePenalties shuts out an address for some seconds after a sign-in it refuses,
    # and every test, some of which are refused on purpose, comes from one address.
    exec /usr/sbin/sshd -D -e \
      -o PerSourcePenalties=no \
      -o PasswordAuthentication=yes \
      -o AllowTcpForwarding=no \
      -o "Subsystem=sftp internal-sftp" \
      -o ForceCommand=internal-sftp
    ;;
  ftp)
    # A client opens a transfer at the address and port the server names, so those must be
    # the ones published on the host rather than the container's own.
    # System users only (-l unix -E), on port 21 (-S). Alpine's build takes short options.
    exec /usr/sbin/pure-ftpd -l unix -E -S 21 \
      -P "$FTP_ADDRESS" -p "$FTP_PASSIVE_FIRST:$FTP_PASSIVE_LAST"
    ;;
  *)
    echo "entrypoint: serve 'ftp' or 'sftp', not '$1'" >&2
    exit 64
    ;;
esac
