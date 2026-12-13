# TileTopia

[![CI](https://github.com/GeoLang/tiletopia/actions/workflows/ci.yml/badge.svg)](https://github.com/GeoLang/tiletopia/actions)
[![License: AGPL-3.0](https://img.shields.io/badge/License-AGPL--3.0-blue.svg)](LICENSE)

TileTopia is a self-hosted 3D Tiles server. It tiles point clouds, meshes and
vector files, serves terrain, and exposes assets to CesiumJS through its REST
and Ion-compatible APIs. The current source adds imagery endpoints and IFC
coordination tools that postdate the `v0.4.4` image.

## Quick Start

Run the published image with a named volume for its data:

```sh
docker run --name tiletopia-demo -p 127.0.0.1:3000:3000 \
  -e TILETOPIA_ION_BASE_URL=http://localhost:3000 \
  -e TILETOPIA_JWT_SECRET="$(openssl rand -hex 32)" \
  -v tiletopia-data:/data ghcr.io/geolang/tiletopia
```

Set the origin to the address clients will use if they open the service
from another machine and publish the port on the interface they can reach.
Try [uploading four sample points and fetching their tileset](docs/reference.md#try-a-point-cloud-upload).

## Documentation

- [Input formats and tiling](docs/reference.md#tiling), [Gaussian splats](docs/reference.md#gaussian-splats) and [IFC coordination](docs/reference.md#model-coordination)
- [Build from source](docs/reference.md#build) and [use with CesiumJS](docs/reference.md#use-with-cesiumjs)
- [Terrain](docs/reference.md#terrain-sources), [imagery](docs/reference.md#imagery-tiles) and [vector tiles](docs/reference.md#vector-tilesets)
- [REST API](docs/reference.md#rest-api) and [current limitations](docs/reference.md#not-implemented)
- [GitHub Pages](https://geolang.github.io/tiletopia/)

## License

AGPL-3.0-or-later, see [LICENSE](LICENSE).

Copyright (C) 2026 Grok Image Compression Inc.
