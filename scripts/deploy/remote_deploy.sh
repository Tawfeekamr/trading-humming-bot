#!/usr/bin/env bash
# ════════════════════════════════════════════════════════════════════
# Runs ON THE EC2 HOST (as root, via AWS SSM send-command from
# .github/workflows/deploy.yml). Not meant for the CI runner.
#
#   remote_deploy.sh <target_sha> <prev_sha> <aws_region>
#
# 1. Tags the images of the currently running containers as :rollback.
# 2. Syncs secrets from SSM Parameter Store into .env.docker (rotation-safe).
# 3. Checks out <target_sha> exactly and runs the stack with IMAGE_TAG=<target_sha>.
# 4. Waits (bounded) for every service to be healthy. On failure it rolls back
#    to <prev_sha> + the :rollback images and exits non-zero so CI fails.
#
# The workflow copies this file to /tmp before running it (git show), because
# the script itself checks out other commits while it runs.
#
# Never `set -x` here: the secret sync handles plaintext values.
# ════════════════════════════════════════════════════════════════════
set -uo pipefail

TARGET_SHA="${1:?target sha required}"
PREV_SHA="${2:?previous sha required}"
REGION="${3:?aws region required}"

APP_DIR=/home/ec2-user/trading-humming-bot
COMPOSE_FILE=docker-compose.rust.yml
SERVICES="rust-bot signal-listener regime-pusher scout-bot"
HEALTH_TIMEOUT="${HEALTH_TIMEOUT:-120}"   # seconds, after `up -d` returns
UP_TIMEOUT="${UP_TIMEOUT:-300}"           # seconds, cap on `up -d` itself
PARAM_PREFIX="/trading-bot"

# image repo  ->  container_name (from docker-compose.rust.yml)
BOT_IMAGE=ghcr.io/tawfeekamr/trading-bot
BOT_CONTAINER=trading-bot-rust
SIG_IMAGE=ghcr.io/tawfeekamr/trading-signal-listener
SIG_CONTAINER=trading-signal-listener

log() { echo "[deploy $(date -u +%H:%M:%S)] $*"; }

if ! [[ "$TARGET_SHA" =~ ^[0-9a-f]{40}$ ]]; then
  log "ERROR: target sha is not a 40-char hex commit: $TARGET_SHA"; exit 2
fi

cd "$APP_DIR" || { log "ERROR: $APP_DIR missing"; exit 2; }

compose() { docker compose -f "$COMPOSE_FILE" "$@"; }

# ── 1. Remember what is running now ──────────────────────────────────
# Tag by image ID (not by name) so this works whether the old containers
# were started from :latest (pre-IMAGE_TAG compose) or from a :<sha> tag.
HAVE_ROLLBACK=true
tag_previous() {
  local container=$1 repo=$2 id
  if id=$(docker inspect --format '{{.Image}}' "$container" 2>/dev/null) && [ -n "$id" ]; then
    docker tag "$id" "$repo:rollback"
    log "previous $container image $id tagged $repo:rollback"
  else
    log "WARNING: no running $container; rollback will not be possible"
    HAVE_ROLLBACK=false
  fi
}
tag_previous "$BOT_CONTAINER" "$BOT_IMAGE"
tag_previous "$SIG_CONTAINER" "$SIG_IMAGE"
log "previous commit: $PREV_SHA  target commit: $TARGET_SHA"

# ── 2. Secrets from SSM Parameter Store ──────────────────────────────
# The OWNER must create these once (SecureString), e.g.:
#   aws ssm put-parameter --region ap-northeast-1 --type SecureString \
#     --name /trading-bot/BINANCE_FUTURES_KEY --value '<key>'
#   aws ssm put-parameter --region ap-northeast-1 --type SecureString \
#     --name /trading-bot/BINANCE_FUTURES_SECRET --value '<secret>'
# To rotate: `put-parameter --overwrite` and redeploy. If a parameter does not
# exist (or cannot be read), the existing line in the env file is left as is
# and the deploy continues with a warning.
upsert_env() {  # upsert_env <file> <KEY>  (value read from $SECRET_VALUE)
  local file=$1 key=$2 tmp
  tmp=$(umask 077 && mktemp) || return 1
  KEY="$key" awk '
    BEGIN { k = ENVIRON["KEY"]; v = ENVIRON["SECRET_VALUE"]; done = 0 }
    index($0, k "=") == 1 { if (!done) print k "=" v; done = 1; next }
    { print }
    END { if (!done) print k "=" v }
  ' "$file" > "$tmp" && cat "$tmp" > "$file"   # cat keeps the file's owner/mode
  local rc=$?
  rm -f "$tmp"
  return $rc
}
sync_param() {  # sync_param <file> <NAME>
  local file=$1 name=$2
  if ! command -v aws >/dev/null 2>&1; then
    log "WARNING: aws CLI not on host; $name not synced"; return 0
  fi
  if ! SECRET_VALUE=$(aws ssm get-parameter --region "$REGION" --with-decryption \
        --name "$PARAM_PREFIX/$name" --query Parameter.Value --output text 2>/dev/null) \
     || [ -z "$SECRET_VALUE" ] || [ "$SECRET_VALUE" = "None" ]; then
    unset SECRET_VALUE
    log "WARNING: SSM parameter $PARAM_PREFIX/$name not found/readable; $name in $(basename "$file") left unchanged"
    return 0
  fi
  export SECRET_VALUE
  if upsert_env "$file" "$name"; then
    log "$name synced from Parameter Store into $(basename "$file") (value not shown)"
  else
    log "WARNING: failed to write $name into $(basename "$file")"
  fi
  unset SECRET_VALUE
}
ENV_DOCKER="$APP_DIR/.env.docker"
if [ ! -f "$ENV_DOCKER" ]; then (umask 077 && : > "$ENV_DOCKER"); fi
sync_param "$ENV_DOCKER" BINANCE_FUTURES_KEY
sync_param "$ENV_DOCKER" BINANCE_FUTURES_SECRET

# ── 3. Deploy the exact commit + image tag ───────────────────────────
if ! git checkout --quiet --force --detach "$TARGET_SHA"; then
  log "ERROR: git checkout $TARGET_SHA failed"; exit 1
fi
mkdir -p data logs models
export IMAGE_TAG="$TARGET_SHA"

if ! compose pull 2>&1; then
  log "ERROR: image pull for $TARGET_SHA failed; nothing was restarted"
  git checkout --quiet --force --detach "$PREV_SHA" || true
  exit 1
fi

# Keep the outgoing containers' logs: --force-recreate deletes them, so every
# deploy used to wipe the log history (the Dec 2026 audit could not scan past
# the last deploy). gzip'd per container, newest 10 kept. Never fatal.
archive_logs() {
  local dir=logs/containers ts name f
  ts=$(date -u +%Y%m%dT%H%M%SZ)
  mkdir -p "$dir"
  for name in trading-bot-rust trading-signal-listener trading-regime-pusher; do
    docker inspect "$name" >/dev/null 2>&1 || continue
    docker logs --timestamps "$name" 2>&1 | gzip > "$dir/$name-$ts.log.gz" || true
    ls -1t "$dir/$name"-*.log.gz 2>/dev/null | tail -n +11 | while read -r f; do rm -f "$f"; done
  done
  log "archived container logs to $dir/*-$ts.log.gz"
}
archive_logs || true

timeout "$UP_TIMEOUT" docker compose -f "$COMPOSE_FILE" up -d --force-recreate --remove-orphans 2>&1
UP_RC=$?

# ── 4. Bounded health wait ───────────────────────────────────────────
# Healthy = every service running, Docker health "healthy", and no restarts
# since it was created (a crash loop can briefly look healthy).
wait_healthy() {
  local deadline=$(( $(date +%s) + HEALTH_TIMEOUT )) svc cid info state health restarts all_ok
  while :; do
    all_ok=true
    for svc in $SERVICES; do
      cid=$(compose ps -q "$svc" 2>/dev/null)
      if [ -z "$cid" ]; then all_ok=false; info="$svc: no container"; break; fi
      info=$(docker inspect --format '{{.State.Status}} {{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}} {{.RestartCount}}' "$cid" 2>/dev/null)
      read -r state health restarts <<< "$info"
      if [ "${restarts:-0}" != "0" ] || [ "$state" = "exited" ] || [ "$state" = "dead" ] || [ "$health" = "unhealthy" ]; then
        log "UNHEALTHY $svc: state=$state health=$health restarts=$restarts"
        return 1
      fi
      if [ "$state" != "running" ] || { [ "$health" != "healthy" ] && [ "$health" != "none" ]; }; then
        all_ok=false; info="$svc: state=$state health=$health"; break
      fi
    done
    if $all_ok; then log "all services healthy"; return 0; fi
    if [ "$(date +%s)" -ge "$deadline" ]; then
      log "TIMEOUT after ${HEALTH_TIMEOUT}s waiting for health (last: $info)"; return 1
    fi
    sleep 5
  done
}

if [ "$UP_RC" -eq 0 ] && wait_healthy; then
  compose ps 2>&1
  # Keep recent images for manual rollback; only prune ones older than 7 days.
  docker image prune -af --filter "until=168h" 2>&1 | tail -n 3 || true
  log "DEPLOYED $TARGET_SHA"
  exit 0
fi

log "DEPLOY OF $TARGET_SHA FAILED (up rc=$UP_RC)"
compose ps 2>&1
compose logs --tail=40 2>&1

if ! $HAVE_ROLLBACK; then
  log "ERROR: no previous images recorded; cannot roll back"; exit 1
fi

log "ROLLING BACK to commit $PREV_SHA with the previously running images (:rollback)"
git checkout --quiet --force --detach "$PREV_SHA" || log "WARNING: git checkout $PREV_SHA failed"
# Old compose files hard-code :latest and ignore IMAGE_TAG; that still resolves
# to the previously pulled image, because this deploy only pulled :<sha>.
export IMAGE_TAG=rollback
archive_logs || true   # the failed version's logs explain the rollback
timeout "$UP_TIMEOUT" docker compose -f "$COMPOSE_FILE" up -d --force-recreate --remove-orphans --pull never 2>&1
if wait_healthy; then
  log "ROLLBACK OK: running previous images again"
else
  log "ROLLBACK ALSO UNHEALTHY: manual attention needed"
  compose ps 2>&1
fi
exit 1
