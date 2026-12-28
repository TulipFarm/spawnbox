#!/bin/sh
set -eu

# shellcheck source=/dev/null
. "${SPAWNBOX_AWS_HOOK_ENV:-/etc/spawnbox/aws-hook.env}"
export AWS_REGION

find_workers() {
  aws ec2 describe-instances \
    --filters "Name=tag:spawnbox-fleet,Values=$SPAWNBOX_FLEET" \
    "Name=instance-state-name,Values=pending,running,stopping,stopped" "$@" \
    --query 'Reservations[].Instances[].InstanceId' --output text
}

notify() {
  [ -n "${SPAWNBOX_SLACK_WEBHOOK_URL:-}" ] || return 0
  escaped=$(printf %s "$1" | sed 's/\\/\\\\/g; s/"/\\"/g' | tr '\n' ' ')
  curl -fsS -m 5 -H 'Content-Type: application/json' \
    -d "{\"text\":\"$escaped\"}" \
    "$SPAWNBOX_SLACK_WEBHOOK_URL" >/dev/null 2>&1 || true
}

scale_up() {
  # shellcheck disable=SC2086 # subnet IDs separated by spaces
  set -- $SPAWNBOX_SUBNETS
  n=$(printf %s "$SPAWNBOX_REQUEST_ID" | cksum | cut -d' ' -f1)
  shift $((n % $#))
  subnet=$1

  boot=$(mktemp)
  trap 'rm -f "$boot"' EXIT
  cat > "$boot" <<EOF
#!/bin/sh
set -eu
ip=\$(hostname -I | cut -d' ' -f1)
install -d -m 0755 /etc/spawnbox
(
umask 077
cat > /etc/spawnbox/spawnbox.env <<END
SPAWNBOX_ARGS="--preview-url $SPAWNBOX_PREVIEW_URL --primary $SPAWNBOX_PRIMARY_URL --node-listen \$ip:7444 --advertise https://\$ip:7444 --primary-ca-sha256 $SPAWNBOX_PRIMARY_CA_SHA256${SPAWNBOX_WORKER_ARGS:+ $SPAWNBOX_WORKER_ARGS}"
SPAWNBOX_JOIN_TOKEN=$SPAWNBOX_JOIN_TOKEN
END
)
EOF
  if [ -n "${SPAWNBOX_WORKER_SETUP:-}" ]; then
    {
      echo "cat > /etc/spawnbox/worker-setup <<'SPAWNBOX_SETUP_END'"
      cat "$SPAWNBOX_WORKER_SETUP"
      echo "SPAWNBOX_SETUP_END"
      echo "sh /etc/spawnbox/worker-setup"
    } >> "$boot"
  fi
  if [ "${SPAWNBOX_BOOTSTRAP_MODE:-install}" = "preinstalled" ]; then
    cat >> "$boot" <<'EOF'
systemctl enable --now spawnbox
systemctl restart spawnbox
EOF
  else
    cat >> "$boot" <<EOF
installer=\$(mktemp)
trap 'rm -f "\$installer"' EXIT
for try in \$(seq 20); do
  if curl -fsSL https://raw.githubusercontent.com/TulipFarm/spawnbox/main/install.sh -o "\$installer" && ${SPAWNBOX_VERSION:+SPAWNBOX_VERSION="$SPAWNBOX_VERSION" }sh "\$installer"; then
    break
  fi
  if systemctl is-enabled --quiet spawnbox; then
    echo "Spawnbox is installed; systemd keeps starting it until it joins"
    break
  fi
  [ "\$try" -lt 20 ] || exit 1
  sleep 60
done
EOF
  fi
  tags="{Key=spawnbox-fleet,Value=$SPAWNBOX_FLEET},{Key=spawnbox-request,Value=$SPAWNBOX_REQUEST_ID}"
  lt_version="${SPAWNBOX_LAUNCH_TEMPLATE_VERSION:-\$Default}"
  launched=$(aws ec2 run-instances \
    --client-token "$SPAWNBOX_REQUEST_ID" \
    --launch-template "LaunchTemplateId=$SPAWNBOX_LAUNCH_TEMPLATE,Version=$lt_version" \
    --subnet-id "$subnet" \
    --tag-specifications "ResourceType=instance,Tags=[$tags]" "ResourceType=volume,Tags=[$tags]" \
    --user-data "file://$boot" \
    --query 'Instances[].InstanceId' --output text)
  notify "Spawnbox scale_up ($SPAWNBOX_FLEET): launched $launched ($SPAWNBOX_REQUEST_ID)"
  printf '%s\n' "$launched"
}

scale_down() {
  if [ -n "${SPAWNBOX_NODE_SCALE_UP:-}" ]; then
    ids=$(find_workers "Name=tag:spawnbox-request,Values=$SPAWNBOX_NODE_SCALE_UP")
  else
    ip=$(printf %s "$SPAWNBOX_NODE_URL" | sed 's|^https://||; s|:.*||')
    ids=$(find_workers "Name=private-ip-address,Values=$ip")
  fi
  if [ -z "$ids" ]; then
    echo "no instance of $SPAWNBOX_FLEET for $SPAWNBOX_NODE_ID; already stopped"
    return 0
  fi
  # shellcheck disable=SC2086 # one or more instance IDs
  terminated=$(aws ec2 terminate-instances --instance-ids $ids \
    --query 'TerminatingInstances[].InstanceId' --output text)
  notify "Spawnbox scale_down ($SPAWNBOX_FLEET): terminated $terminated (${SPAWNBOX_NODE_ID:-${SPAWNBOX_NODE_SCALE_UP:-unknown}})"
  printf '%s\n' "$terminated"
}

case "${1:-}" in
scale_up) scale_up ;;
scale_down) scale_down ;;
*) echo "usage: $0 scale_up|scale_down" >&2; exit 2 ;;
esac
