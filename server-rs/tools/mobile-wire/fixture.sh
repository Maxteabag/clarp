#!/usr/bin/env bash
# Run only on the pinned build VM. Plain loopback inside a new network namespace.
set -euo pipefail
docker_cmd=(/usr/bin/docker --host=unix:///var/run/docker.sock)
identity=$({ hostname; cat /etc/machine-id; "${docker_cmd[@]}" info --format '{{.ID}} {{.Name}}'; } | sha256sum)
[[ ${identity%% *} == fcb232e1a2036def495bb91807f9ccfb6344a678f9a6ab427c90371a086c8844 ]] || { echo "Unexpected fixture VM or daemon" >&2; exit 2; }
image=sha256:5b5fe805d367f8f5a359ded6ab2652b7f9a206453ee6ee789c0045ba6ec15016
[[ $("${docker_cmd[@]}" image inspect "$image" --format '{{.Id}}') == "$image" ]]
tools=$(dirname "$(realpath "$0")")
bins=$(realpath "$1")
shift
[[ -f $bins/clarp-host && -f $bins/clarp-shim ]]
mounts=()
for file in clarp-host clarp-shim; do
  [[ ! -L "$bins/$file" ]]
  mounts+=(--mount "type=bind,src=$bins/$file,dst=/opt/bin/$file,readonly")
done
for file in libbrotlicommon.so.1 libbrotlidec.so.1; do
  mounts+=(--mount "type=bind,src=$(realpath "/lib/x86_64-linux-gnu/$file"),dst=/opt/lib/$file,readonly")
done
# NET_ADMIN is scoped to an otherwise empty --network none namespace.
# It is never given to the server or any of its children.
role=(--user 65534:65534)
if [[ " ${*} " == *' --client '* ]]; then
  client=$(realpath "${MOBILE_CLIENT:?set MOBILE_CLIENT to the Linux lab client directory}")
  [[ -f "$client/replay" && ( " ${*} " == *' --loss '* || " ${*} " == *' --lists '* || " ${*} " == *' --pages '* || " ${*} " == *' --mixed '* || " ${*} " == *' --interrupt '* ) ]]
  mounts+=(--mount "type=bind,src=$client,dst=/opt/client,readonly")
fi
if [[ " ${*} " == *' --loss '* ]]; then
  role=(--user 0:0 --cap-add NET_ADMIN --cap-add SETUID --cap-add SETGID)
  for file in libbpf.so.1 libelf.so.1 libmnl.so.0 libcap.so.2 libxtables.so.12; do
    mounts+=(--mount "type=bind,src=$(realpath "/lib/x86_64-linux-gnu/$file"),dst=/opt/lib/$file,readonly")
  done
  mounts+=(--mount "type=bind,src=/usr/sbin/tc,dst=/opt/bin/tc,readonly")
fi
exec "${docker_cmd[@]}" run --rm --pull never --init --network none --read-only --cap-drop ALL \
  --security-opt no-new-privileges --ulimit nofile=65536:65536 "${role[@]}" \
  --tmpfs /tmp:rw,nosuid,nodev --tmpfs /world:rw,nosuid,nodev,uid=65534,gid=65534,mode=755 \
  "${mounts[@]}" --mount "type=bind,src=$tools,dst=/lab,readonly" \
  -e LD_LIBRARY_PATH=/opt/lib -w /world "$image" python3 -B -u /lab/probe.py "$@"
