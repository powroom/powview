# The two servers of tests/openssh.rs. The password and the keys are for tests only, and the images
# are never published.

# PostgreSQL with a certificate for the host name `postgres`, signed by an authority of its own.
FROM postgres:19-alpine AS postgres
RUN apk add --no-cache openssl \
    && mkdir /tls \
    && cd /tls \
    && openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -days 3650 \
      -subj '/CN=Test CA' -keyout ca.key -out ca.crt \
    && openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc \
      -subj '/CN=postgres' -keyout server.key -out server.csr \
    && echo 'subjectAltName = DNS:postgres' > server.ext \
    && openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -days 3650 \
      -extfile server.ext -out server.crt \
    && chown postgres server.key
CMD ["postgres", "-c", "ssl=on", "-c", "ssl_cert_file=/tls/server.crt", "-c", "ssl_key_file=/tls/server.key"]

# OpenSSH for the user `tunnel`, who signs in with a password or with a key that has a passphrase.
FROM alpine:3.25 AS sshd
RUN apk add --no-cache openssh-server openssh-keygen \
    && adduser -D tunnel \
    && echo 'tunnel:test-password' | chpasswd \
    && mkdir /keys \
    && ssh-keygen -q -t ed25519 -N '' -f /keys/host_key \
    && ssh-keygen -q -t ed25519 -N 'test-passphrase' -f /keys/client_key \
    && printf '%s\n' 'HostKey /keys/host_key' 'AuthorizedKeysFile /keys/client_key.pub' \
      'AllowTcpForwarding yes' > /etc/ssh/sshd_config
CMD ["/usr/sbin/sshd", "-D", "-e"]
