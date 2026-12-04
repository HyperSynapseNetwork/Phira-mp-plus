> **历史/过渡说明**：本文件来自 vendored `phira-mp`，其中的 HSNPhira 监控代理配置仅用于旧部署迁移，不是 PMP 通用插件契约。

# phira-mp

`phira-mp` 是一个用 Rust 开发的项目。 以下是部署和运行该项目服务端的步骤。

简体中文 | [English Version](README.md)

## 环境

- Rust 1.70 或更高版本

## 服务端安装

### 对于 `Linux` 用户

#### 依赖

首先，如果尚未安装 Rust，请安装。 您可以按照 https://www.rust-lang.org/tools/install 中的说明进行操作

对于 Ubuntu 或 Debian 用户，如果尚未安装“curl”，请使用以下命令进行安装：

```shell
sudo apt install curl
```

对于 Fedora 或 CentOS 用户，请使用以下命令：

```shell
sudo yum install curl
```

安装curl后，使用以下命令安装Rust：

```shell
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

然后，构建项目：

```shell
cargo build --release -p phira-mp-server
```

#### 运行服务端

您可以使用以下命令运行该应用程序：

```shell
RUST_LOG=info target/release/phira-mp-server
```

也可以通过参数指定端口：

```shell
RUST_LOG=info target/release/phira-mp-server --port 8080
```

### For docker

1. 创建 Dockerfile

```
FROM ubuntu:22.04

RUN apt-get update && apt-get -y upgrade && apt-get install -y curl git build-essential pkg-config openssl libssl-dev

RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
ENV PATH="/root/.cargo/bin:${PATH}"
WORKDIR /root/
RUN git clone https://github.com/TeamFlos/phira-mp
WORKDIR /root/phira-mp
RUN cargo build --release -p phira-mp-server

ENTRYPOINT ["/root/phira-mp/target/release/phira-mp-server", "--port", "<preferred-port>"]
```

2. 构建镜像
   `docker build --tag phira-mp .`

3. 运行容器
   `docker run -it --name phira-mp -p <prefered-port>:<preferred-port> --restart=unless-stopped phira-mp`

#### 监控

您可以检查正在运行的进程及其正在侦听的端口：

```shell
ps -aux | grep phira-mp-server
netstat -tuln | grep 12346
```
![result](https://i.imgur.com/NXC54ZZ.png)

## 对于 Windows 或 Android 用户

查看: [https://docs.qq.com/doc/DU1dlekx3U096REdD](https://docs.qq.com/doc/DU1dlekx3U096REdD)

## HSNPhira 特供

提供了房间状态监控功能，与 phira-web-monitor/monitor-proxy 配合使用。

运行前要设置环境变量：

```
export HSN_SECRET_KEY=<some_random_secret_key>
```

这里的 secret key 需要和 phira-web-monitor/monitor-proxy 设置的相同。
