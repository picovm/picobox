# Trinity (github.com/kernelslacker/trinity) at a pinned commit, for
# fuzz_kernel (kernel.rs): sid, as the commit needs newer kernel headers
# than a stable release's; without the Bluetooth ISO address, as the
# headers have no struct sockaddr_iso. No recommends: git's would add
# openssh-client, whose systemd-sysusers fails here.
FROM debian:sid@sha256:cf37f6d96046c3478f10bfaa54e79acfad87431c7d571e3d319e42acb910f274
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
	ca-certificates gcc git libc6-dev linux-libc-dev make
RUN git clone -q https://github.com/kernelslacker/trinity /trinity && cd /trinity \
	&& git checkout -q 216a8b36b26aea8b8aa733dead98f906fb8dc7b1 \
	&& sed -i '/^\tcase 4: {$/,/^\t}$/d' net/proto/bluetooth.c \
	&& ./configure && make -j"$(nproc)"
