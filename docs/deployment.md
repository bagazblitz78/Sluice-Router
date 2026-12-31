# Deployment

| Situation | Use |
| --- | --- |
| One machine | Native binaries with [systemd](../deploy/systemd/sluice.service) |
| One container host | [Compose](../deploy/docker/compose.yaml) |
| Kubernetes, one replica | [single](../deploy/kubernetes/single/sluice.yaml), or the [Helm chart](../deploy/helm/sluice) |
| Several replicas | [distributed mode](distributed.md) with Redis |

**Never run several replicas on separate SQLite files without Redis.** Each would enforce the whole budget by itself. The Helm chart refuses to render that combination.

## systemd

```sh
sudo install target/release/sluice target/release/sluiced /usr/local/bin/
sudo useradd --system --home-dir /var/lib/sluice --shell /usr/sbin/nologin sluice
sudo install -d /etc/sluice && sudo install -m 644 config/examples/production.toml /etc/sluice/sluice.toml
sudo install -m 600 /dev/null /etc/sluice/sluice.env    # NAME=value lines with provider keys
sudo install -m 644 deploy/systemd/sluice.service /etc/systemd/system/
sudo systemctl enable --now sluice
sudo -u sluice sluice -c /etc/sluice/sluice.toml key create --name admin --role super_admin
```

`systemctl reload sluice` applies configuration changes without dropping streams.

## Docker Compose

```sh
docker compose -f deploy/docker/compose.yaml up -d --build
docker compose -f deploy/docker/compose.yaml exec sluice sluice key create --name admin --role super_admin
```

Edit `deploy/docker/sluice.toml` first. Inside a container `127.0.0.1` is the container itself, so reach services on the host through `host.docker.internal`. Ports are published on localhost only.

`--profile observability` adds Prometheus and Grafana; set `GRAFANA_ADMIN_PASSWORD` first. The `distributed` profile is for development.

## Kubernetes

Build and push the image, create the secret named at the top of each manifest, then `kubectl apply -f deploy/kubernetes/single/sluice.yaml`. The management port stays on pod loopback; use `kubectl port-forward`.

## TLS

Either terminate TLS in a proxy ([nginx example](../deploy/nginx/sluice.conf)) or in Sluice:

```toml
[server.tls]
cert_path = "/etc/sluice/tls.crt"
key_path = "/etc/sluice/tls.key"
# client_ca_path = "/etc/sluice/clients-ca.pem"   # requires client certificates
```

Renewed certificate files are picked up automatically. A proxy must not buffer responses or retry requests; the example disables both. List it in `security.trusted_proxies`, otherwise its address is used for the allowlist.

## Backup and upgrades

```sh
sluice database backup /backups/sluice.db
```

Backups are consistent while running. Also back up `audit.key` and `payload.key`, stored beside the database: without them, audit signatures and captured prompts cannot be read. `sluice database restore FILE` needs the gateway stopped. Migrations run at startup; back up before upgrading.
