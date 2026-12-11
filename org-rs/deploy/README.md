# Run a Pod organization

The control plane handles membership, sign-in, room history and Host assignments. A
personal Host works without it. A managed Host is a separate service assigned by
an administrator. Creating an organization alone does not create workstations.

## Start on one Linux machine

From this directory, with Docker Compose, OpenSSL and a local Docker daemon installed,
run the following commands. A TLS proxy on the same machine can reach port 8787.

```sh
./prepare-bootstrap
docker compose up --build -d pod-org-host
curl -fsS http://127.0.0.1:8787/healthz
curl -fsS http://127.0.0.1:8787/.well-known/pod-org.json
```

The helper creates a new random value once and refuses to replace it. The parent
directory is accessible only to the operator. The file is readable by the non-root
container process through its read-only bind mount. If you supply the file yourself,
set `POD_ORG_BOOTSTRAP_FILE` to its path and check the container can read it.
Keep the secret outside source control. The image build accepts only the workspace
manifests and crates. Never mount the Docker socket into a Host.

Open the organization setup form on a trusted device over HTTPS and enter the
one-time value, display name and work email. The first owner can then invite
members or configure SSO. The token file is read at startup and must stay
mounted for subsequent starts. After successful bootstrap it no longer grants
access. Existing deployments that previously supplied a token via the command
line must move that value to the file before switching Compose versions.

Keep the named volume on a local persistent filesystem. Back up the database and
signing key together while the service is stopped. Use a separate project name,
port and volume for each instance. Recreate the container with a previous image
and a compatible snapshot to roll back. Test restores on an isolated network.

## Other deployment options

- [Enterprise pilot](enterprise-pilot/README.md) adds optional gateway and Host
  integration examples. It uses a different Compose service name.
- [Terraform](terraform/main.tf) manages an alternative deployment on an existing
  Docker host. Choose either Terraform or Compose to own each instance.
- [Azure Bicep](azure/main.bicep) provisions a private VM and network interface.
  It expects an existing private subnet, security group, pinned Gen2 Linux gallery
  image with Trusted Launch support, SSH public key and unattached managed data disk
  in the same region. The image must include the container runtime. Configure it
  to mount the existing disk by filesystem UUID before Docker starts, with the
  Docker data root on that disk. Verify the mount before starting the workload.
  The template detaches the data disk when the VM is deleted. It configures no
  public IP, gateway, DNS, certificate, credentials or application deployment.

### Terraform preview

Build the image on the target Docker host and create the bootstrap file there.
The Docker provider follows the configured Docker endpoint. Only the path enters
the Terraform plan, so pass an absolute path on that host.

```sh
docker build -t pod-org-host:local -f Dockerfile ..
export TF_VAR_image_id="$(docker image inspect pod-org-host:local --format '{{.Id}}')"
export TF_VAR_bootstrap_file="$PWD/secrets/bootstrap"
terraform -chdir=terraform init
terraform -chdir=terraform plan
```

Review the plan before applying. A protected volume prevents accidental removal.
Use a unique instance name and an unused loopback port. Keep state private.

### Offline checks

```sh
python3 tests/test_deploy.py
terraform -chdir=terraform fmt -check
terraform -chdir=terraform validate
bicep build azure/main.bicep --no-restore
```

Validation checks syntax and local invariants. Cloud resource availability, network
policy, OIDC redirect registration, TLS, and the real device pairing path require
separate integration checks.
