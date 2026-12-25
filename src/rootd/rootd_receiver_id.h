#pragma once
#include <stdbool.h>

// Read only the public identity used for the receiver's iAP2 announcement.
bool rootd_receiver_id(const char *base, char device[64], char public_hex[65]);
