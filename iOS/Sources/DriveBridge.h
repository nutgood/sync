#pragma once
#include <stdint.h>

// An owned, blocking, full-duplex descriptor, or -1 on startup failure.
// Send one JSON path line followed by the Drive worker's JSON commands.
int32_t fsync_drive_ios_open_v1(void);
