# RIPR CI tool image
This is a staging recipe for Linux/amd64 GitHub-hosted CI. No workflow calls it and no image is approved. It packages the stable tools used by the existing RIPR evidence job, not Perl LSP or an xtask executable. Build xtask from the exact merge-group checkout in the qualifying environment.

Build with an empty context on an admitted builder:

```sh
docker build --platform linux/amd64 --no-cache --iidfile /tmp/perl-ripr-ci.iid - < .docker/ripr-ci/Dockerfile
```

The Debian package pins come from the observed Bookworm run, not a verified build of this recipe. A missing pin is a failed qualification, not permission to substitute package versions. Use the image ID to inspect the OS, architecture, installed package inventory, tool versions, Cargo install metadata and RIPR binary hash. Verify the manifest and installed binary again if a reviewed image is later distributed. A local image ID is not a registry manifest digest.

Before activation, compare cold and candidate paths on the same evaluated source with both a clean change and a genuine new gap. Preserve verdicts, exit codes and nonvolatile evidence. Record image setup time, xtask build count and the whole job's runner time separately. Keep current workflows and required checks unchanged until this comparison and the protected image selection are reviewed.

Baseline: [GitHub-hosted evidence job](https://github.com/EffortlessMetrics/perl-lsp-swarm/actions/runs/49064466158/job/150923435569) and [CI cost ledger](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/17075#issuecomment-7662553396).
