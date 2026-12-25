# Project Mercury: Build and Deploy

This document provides instructions for building, deploying, and running the various components of Project Mercury.

## 1. Build Environment

Project Mercury relies on a Docker-based development environment to ensure all native components are built with a consistent toolchain.

**Build the Docker Image:**

First, build the development environment image from the `devenv` directory (assuming it exists at the project root):

```shell
docker build -t mercury-devenv devenv
```

## 2. Bootstrap Node

The native C++ applications can be built and deployed using the included scripts in the development environment.

### Build

Compiles `mercury-bootstrap` native target and strips the binary.

```shell
docker run --rm -v ${PWD}:/workspace -v ${HOME}/.ssh:/workspace/.ssh -w /workspace mercury-devenv /workspace/tools/deploy-bootstrap/build-bootstrap
```

### Deploy

Copies the binary to the target nodes listed in `devenv/deploy-nodes.txt` and launches it in a tmux session.

```shell
docker run --rm -v ${PWD}:/workspace -v ${HOME}/.ssh:/workspace/.ssh -w /workspace mercury-devenv /workspace/tools/deploy-bootstrap/deploy-bootstrap
```

*Optional:* Add `--kill-process` to stop the currently running instance before deploying:

```shell
docker run --rm -v ${PWD}:/workspace -v ${HOME}/.ssh:/workspace/.ssh -w /workspace mercury-devenv /workspace/tools/deploy-bootstrap/deploy-bootstrap --kill-process
```

### Build and Deploy (All-in-one)

Builds the project and, if successful, automatically deploys it.

```shell
docker run --rm -v ${PWD}:/workspace -v ${HOME}/.ssh:/workspace/.ssh -w /workspace mercury-devenv /workspace/tools/deploy-bootstrap/build-deploy-bootstrap --kill-process
```

### Run an isolated network

By default a custom bootstrap node joins the general Mercury network through the default nodes. To keep it separate, start it in isolated mode:

```shell
mercury-bootstrap --port=10807 --isolated
```

| Option | Docker variable | Description |
|---|---|---|
| `--isolated` | `MERCURY_ISOLATED=true` | Never contact the default nodes, and reject every bootstrap node that is not listed in `--bootstrap-nodes`. |
| `--bootstrap-nodes=<urls>` | `MERCURY_BOOTSTRAP_NODES=<urls>` | Comma-separated bootstrap nodes to connect to. Without `--isolated` they are added to the default ones. |

*   **Several nodes:** run each of them with `--isolated`, and list all the others in its `--bootstrap-nodes`. A node that is missing from another one's list is rejected by it.
*   **Apps:** in the connection settings, enter your nodes and turn off adding them to the default ones. Otherwise the app itself stays connected to both networks.
*   **Converting a node that was already in use:** delete its identity file (`/data/bootstrap_identity.key` in Docker) once, so that it gets a new peer ID. The general network remembers the old one for up to a day.
*   **Not access control:** anyone who knows the address of the node can still connect to it with an app. Use a firewall to restrict that.

**Launch legacy Mercury Server**

```shell
mkdir -p /var/app/signaling-server/certs \
&& sudo cp -r /etc/letsencrypt/archive/app.hela.me /var/app/signaling-server/certs/ \
&& sudo chown -R ubuntu:ubuntu /var/app/signaling-server/certs \
&& FULLCHAIN=$(ls -v /var/app/signaling-server/certs/app.hela.me/fullchain*.pem | tail -n1) \
&& PRIVKEY=$(ls -v /var/app/signaling-server/certs/app.hela.me/privkey*.pem | tail -n1) \
&& /var/app/signaling-server/mercury-server \
    --port=8000 \
    --ssl-cert="$FULLCHAIN" \
    --ssl-cert-key="$PRIVKEY" \
    --log-level=verbose
```

## 3. Android App

### Prerequisites

- Android SDK
- Android NDK
- Rust

### Keystore Setup

To sign the release build, you must create a `keystore.config` file in the `src/apps/android/app/` directory.

1.  Create the file: `src/apps/android/app/keystore.config`
2.  Add the following content, replacing placeholder values with your actual keystore information:

    ```properties
    storeFile=<path_to_your_keystore_file>
    storePassword=<your_keystore_password>
    keyAlias=<your_key_alias>
    keyPassword=<your_key_password>
    ```

### Build the APK

Navigate to the `android` app directory and run the `assembleRelease` Gradle task.

```shell
cd src/apps/android
./gradlew assembleRelease
```

The signed release APK will be generated at: `app/build/outputs/apk/release/app-release.apk`.
