# Test-only SSH bastion for Spike C. The credentials below are fixtures; this
# image is never deployed or published.
FROM alpine:3.22

RUN apk add --no-cache openssh-server shadow \
    && adduser -D -s /bin/sh tunnel \
    && echo 'tunnel:spike-password' | chpasswd \
    && ssh-keygen -A \
    # One host key keeps the fingerprint the test pins deterministic.
    && sed -i '/^HostKey /d' /etc/ssh/sshd_config \
    && echo 'HostKey /etc/ssh/ssh_host_ed25519_key' >> /etc/ssh/sshd_config \
    && sed -i 's/^#\?PasswordAuthentication .*/PasswordAuthentication yes/' /etc/ssh/sshd_config \
    && sed -i 's/^#\?AllowTcpForwarding .*/AllowTcpForwarding yes/' /etc/ssh/sshd_config

EXPOSE 22
CMD ["/usr/sbin/sshd", "-D", "-e"]
