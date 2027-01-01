#pragma once

#include <stdbool.h>

// Only the foreground runit entry point owns these children.
bool rootd_service_start(void);
void rootd_service_ready(void);
void rootd_service_stop(void);
