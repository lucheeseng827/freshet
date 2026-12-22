# Freshet on Kubernetes

Plain manifests for the 0.5.0 image (`mancube/freshet`), built with kustomize, and the
two objects that let Argo CD or Flux deploy them from Git.

```
kubernetes/
  state-server/      StatefulSet (one replica, a volume) + Service :8790
  serve/             Deployment (one replica) + Service :8788, reads ConfigMap freshet-project
  examples/shop/     both, the shop's models as a ConfigMap, and a Job that plans each change
gitops/
  argocd/application.yaml          an Application with automated prune and self-heal
  flux/gitrepository.yaml          the source
  flux/freshet-shop.yaml           a Kustomization that builds examples/shop and waits
```

## Run it

```bash
kustomize build kubernetes/examples/shop          # what the cluster gets
kubectl create namespace freshet
kubectl -n freshet create secret generic freshet-state-server-tokens \
  --from-literal=write-token=… --from-literal=read-token=…
kubectl -n freshet create secret generic freshet-serve-token --from-literal=token=…
kubectl apply -k kubernetes/examples/shop
kubectl -n freshet logs job/freshet-plan
```

Or point Argo CD or Flux at your copy (one of them per namespace): edit `repoURL` /
`url` and the path, then `kubectl apply` the files under `gitops/`.

For your own project, copy `examples/shop`, put your models in `project/`, list them in
its `configMapGenerator`, and change `/v1/shop` to your project's name in both `--state`
URLs: the Job's, in `plan-job.yaml`, and `freshet-serve`'s, in `kustomization.yaml`.

## What the manifests hold to

- **No token in a manifest.** Two Secrets are named and you bring them: `kubectl create
  secret`, External Secrets, Sealed Secrets, or SOPS (Flux decrypts it natively).
- **The `restricted` Pod Security Standard.** Non-root (the image's 65532), no privilege
  escalation, every capability dropped, `RuntimeDefault` seccomp, a read-only root. The
  state server writes only to its volume; `freshet-serve` and the plan Job write nothing.
- **One state server per volume.** It locks `<dir>/.lock`; a second server on the
  directory refuses to start. The lock is released when the process dies, `SIGKILL`
  included, so a replacement pod takes it.
- **A model change rolls what reads the project.** The ConfigMap's name carries a hash of
  its files: a change renames it, the `freshet-serve` Deployment rolls and the plan Job
  is recreated (Argo CD runs it as a `PostSync` hook; Flux recreates it through
  `kustomize.toolkit.fluxcd.io/force: enabled`). The StatefulSet names no project and
  stays put.
- **The plan Job plans and cannot commit.** It holds the read token and runs with
  `--strict-refs`, so a model reading an undeclared table fails the Job, and with it the
  Argo CD sync or the Flux Kustomization. Whatever runs the plan commits with the write
  token afterwards.
- **The warm planner reads the record.** `freshet-serve` runs with `--state` on the
  state server and the read token: it starts from the last commit, so a restart, a
  reschedule or a rollout plans warm, and before each plan it catches up with any commit
  that landed since. It cannot commit either. For a daemon that commits, give it
  `write-token`; each commit is then a compare-and-swap, refused if another landed first.

## Limits in 0.5.0

- A model change still rolls `freshet-serve`: the plan Job reruns because the
  ConfigMap's name changes, and the Deployment names it too. The new pod starts from
  the state server's last commit, so it plans warm; only its parse of the project is
  redone. A ConfigMap you update in place under one name can use `--watch` instead,
  which follows the kubelet's swap of its `..data` link.
- Staged plans and their tokens live in the `freshet-serve` pod: a restart drops them,
  and a plan made before it must be made again.
- Both servers speak plain HTTP. Inside the cluster they say so when they start;
  terminate TLS at your ingress for anything outside it.
- One replica each: the state server by its lock, `freshet-serve` because a plan's token
  lives in the replica that made it.

## Checked

`kustomize build` (v5.4.3) renders seven objects that pass `kubeconform -strict` on
Kubernetes 1.29 and 1.31; the Argo CD Application and both Flux objects pass against
their CRD schemas. Each container's command was run with the 0.5.0 binaries as user
65532 with nothing writable but the state directory, on a project laid out the way the
kubelet mounts a ConfigMap: the Job planned, and `freshet-serve`, started after a
commit, read that commit from the state server and had nothing to plan. Both servers
exit 0 on `SIGTERM`, and a state server killed with `SIGKILL` gives up its lock to the
next. On a first deploy `freshet-serve` starts with no commit yet and plans cold; if the
state server is not up by then it exits, and the kubelet restarts it until it is. The
manifests have not yet been applied to a live cluster.
