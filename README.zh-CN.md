# in-lan

[English](README.md) | 简体中文

一个部署在私有局域网中的轻量 HTTP/HTTPS 连通性探针。所有通过校验的请求，不论方法和 URL 路径（除非做了限制），都返回 `200 OK`，响应体为 `ok`。

未通过校验的请求返回空的 `404 Not Found`。服务不返回错误信息，也不暴露服务端标识。

## 功能

- **一个端口，两种协议。** 同一端口同时响应 `http://` 和 `https://`。服务读取每个连接的第一个字节：TLS 握手走 HTTPS，其他走明文 HTTP。两者响应完全相同，HTTP 不会重定向到 HTTPS。
- **可传入自己的证书，否则自动自签。** 没有证书时，首次启动会生成一张 10 年有效期的 ECDSA P-256 自签证书，之后每次启动复用。
- **不产生日志文件。** 访问日志只输出到 stdout（方法、路径和状态码；从不包含可能带 token 的查询串）。仓库自带的 `compose.yaml` 把 Docker 日志驱动设为 `none`，不会写入磁盘。

## 配置

| 环境变量 | 默认值 | 说明 |
| --- | --- | --- |
| `PORT` | `8080` | HTTP 和 HTTPS 共用的监听端口 |
| `PATHNAME` | 空 | 可选，精确匹配的 URL 路径，例如 `/health` |
| `TOKEN` | 空 | 可选，要求查询参数 `token` 等于该值 |
| `TLS_CERT_FILE` | `/data/cert.pem` | PEM 格式证书（可包含完整证书链） |
| `TLS_KEY_FILE` | `/data/key.pem` | PEM 格式私钥（PKCS#8、PKCS#1/RSA 或 SEC1/EC） |

路径与 token：

- `PATHNAME` 为空：接受任意请求路径。
- `PATHNAME` 非空：请求路径必须完全一致。
- `TOKEN` 为空：不做认证。
- `TOKEN` 非空：必须恰好有一个 `token` 查询参数且值匹配。
- 任一校验失败，返回空的 `404`。
- token 比较使用常量时间的字节比较。

连接建立后 10 秒内没有发送任何数据（或没有发完请求头）会被关闭。

## HTTPS 证书

启动时按以下规则选择证书：

| 情况 | 结果 |
| --- | --- |
| `/data/cert.pem` 和 `/data/key.pem` 都存在 | 直接使用 |
| 两个都不存在 | 在该目录生成自签证书，以后启动复用 |
| 两个都不存在且 `/data` 不可写 | 使用内存中的自签证书（每次重启都会变化），并输出一条警告 |
| 只存在其中一个 | 启动失败 |
| 同时设置了 `TLS_CERT_FILE` 和 `TLS_KEY_FILE` | 使用指定文件；读取失败则启动失败 |
| 只设置了其中一个变量 | 启动失败 |

- 自签证书有效期 10 年，`CN=in-lan`，SAN 为 `localhost`、`127.0.0.1` 和 `in-lan`。客户端需要跳过校验（`curl -k`）或显式信任这张证书。
- 生成的文件权限为 `0644`，方便在 NAS 上复制或替换。
- **使用自己的证书：** 把证书以 `cert.pem` 和 `key.pem` 放进挂载目录（或用两个环境变量指向其他文件），然后重启容器。证书只在启动时读取。
- **重新生成自签证书：** 删除这两个文件后重启。

## 本地运行

安装 Rust 后执行：

```sh
cargo test
cargo run
```

本地通常没有 `/data` 目录，因此会使用内存中的证书。测试：

```sh
curl -i  http://127.0.0.1:8080/anything
curl -ik https://127.0.0.1:8080/anything
```

## 使用 Docker 构建和运行

构建镜像：

```sh
docker build -t in-lan:local .
```

使用默认配置运行，证书保存在 `./data`：

```sh
docker run -d --name in-lan --restart unless-stopped \
  -p 8080:8080 \
  -v ./data:/data \
  in-lan:local
```

限制路径并启用 token：

```sh
docker run -d --name in-lan --restart unless-stopped \
  -p 8080:8080 \
  -v ./data:/data \
  -e PATHNAME=/health \
  -e TOKEN='replace-with-a-long-random-value' \
  in-lan:local
```

验证：

```sh
curl -i  'http://127.0.0.1:8080/health?token=replace-with-a-long-random-value'
curl -ik 'https://127.0.0.1:8080/health?token=replace-with-a-long-random-value'
curl -i  'http://127.0.0.1:8080/health?token=wrong'
```

`docker run` 默认使用 `json-file` 日志驱动，会把访问日志存到宿主机。加上 `--log-driver none` 可以避免。

## 使用 Docker Compose 部署

修改 `compose.yaml` 中带注释的值（`ports`、`PATHNAME`、`TOKEN`），然后执行：

```sh
docker compose pull
docker compose up -d
docker compose ps
```

- `compose.yaml` 同级的 `./data` 目录用于存放证书，不存在时 Docker 会在首次启动时创建。
- 日志已关闭（`driver: none`），`docker logs` 不会有输出。如果容器启动失败，先注释掉 `logging` 配置，重新执行 `docker compose up -d`，再查看 `docker compose logs`。

镜像由 GitHub Actions（`.github/workflows/docker.yml`）构建，发布到 `ghcr.io/lqzhgood/in-lan`，支持 `linux/amd64` 和 `linux/arm64`。不要把真实的 `TOKEN` 或 `data/` 里的私钥提交到仓库。

## NAS / 私有网络注意事项

- 只在 NAS 所在局域网发布端口。不要配置路由器端口转发，也不要通过公网反向代理暴露。
- 如果启用了 NAS 防火墙，只允许需要探测的局域网/VLAN 访问该 TCP 端口。
- Docker 端口发布可能让服务在宿主机之外也能访问；请检查 NAS 防火墙和路由器规则，不要以为“跑在 NAS 上”就一定是私有的。
- 查询参数中的 token 是共享密钥。走明文 HTTP 时它不加密；如果流量经过不可信网络，请使用 `https://`。查询串可能被客户端和中间设备记录，不要把 token 放在公开的 URL 或日志里。
- 返回空响应并不能让监听中的 TCP/HTTP 服务无法被发现，只是避免返回有信息量的内容或暴露哪项校验失败。

## 容器细节

- 多阶段构建：Rust 工具链只在构建镜像中，不进入运行镜像。
- TLS 使用 rustls，加密后端为 *ring*（TLS 1.2 和 1.3）。
- 以 root 运行，这样新建的 `./data` 绑定挂载无需在 NAS 上 `chown` 即可写入。它在 `./data` 中创建的文件属主为 root。
- 容器内监听 `0.0.0.0`，以便 Docker 端口发布能访问到。
- 只有 `/data` 会被写入，且仅在生成自签证书时写入。
