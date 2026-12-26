# Debian or Ubuntu with a real systemd: the servers of up.sh.
ARG BASE=debian:12-slim
FROM $BASE
RUN apt-get update -qq \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
      systemd systemd-sysv dbus iproute2 curl ca-certificates openssl iptables procps python3 ufw openssh-server sudo \
 && rm -f /lib/systemd/system/multi-user.target.wants/* /etc/systemd/system/*.wants/* \
      /lib/systemd/system/sockets.target.wants/*udev*
COPY certbot /usr/bin/certbot
RUN chmod 755 /usr/bin/certbot \
 && echo root:labpass | chpasswd \
 && useradd -m -s /bin/bash op && echo op:labpass | chpasswd \
 && echo 'op ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/op \
 && printf 'PermitRootLogin yes\nPasswordAuthentication yes\n' > /etc/ssh/sshd_config.d/lab.conf
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
