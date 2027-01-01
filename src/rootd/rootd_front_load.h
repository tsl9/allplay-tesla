#pragma once

#include "rootd_front_patch.h"

// The caller owns the prepared pair and must free it after one attempt.
// Loading requires a fresh, detached H4 tunnel, before btd or btattach start.
typedef struct TcuFiles TcuFiles;
const char *rootd_front_prepare(const AllplayAdapter *front, const FrontPatch *cold,
                                TcuFiles **files);
const char *rootd_front_load(const AllplayAdapter *front, TcuFiles *files);
