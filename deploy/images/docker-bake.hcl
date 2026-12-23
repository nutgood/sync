# Build once per native architecture. Bake shares Rust and web stages.
group "default" {
  targets = ["sync", "drive", "sync-host"]
}

variable "REVISION" {
  default = "local"
}
variable "SOURCE" {
  default = "https://github.com/nutgood/sync"
}
variable "CARGO_BUILD_JOBS" {
  default = "4"
}

target "_common" {
  context = "."
  dockerfile = "Dockerfile.drive"
  args = { CARGO_BUILD_JOBS = CARGO_BUILD_JOBS }
  labels = {
    "org.opencontainers.image.source" = SOURCE
    "org.opencontainers.image.revision" = REVISION
  }
}

target "sync" {
  inherits = ["_common"]
  target = "sync-api"
  tags = ["sync-ci/sync:local"]
  labels = { "org.opencontainers.image.title" = "Sync API and administration" }
}

target "drive" {
  inherits = ["_common"]
  target = "drive-web"
  tags = ["sync-ci/drive:local"]
  labels = { "org.opencontainers.image.title" = "Drive web app" }
}

target "sync-host" {
  inherits = ["_common"]
  target = "combined"
  tags = ["sync-ci/sync-host:local"]
  labels = { "org.opencontainers.image.title" = "Sync, Drive and administration" }
}
