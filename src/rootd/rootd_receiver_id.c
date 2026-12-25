#include "rootd_receiver_id.h"
#include <openssl/pem.h>
#include <string.h>
#include <stdio.h>

static bool read_one_line(const char *path, char *out, size_t cap) {
    if (!cap) return false;
    out[0] = '\0';
    FILE *f = fopen(path, "r");
    if (!f) return false;
    char *r = fgets(out, (int)cap, f);
    fclose(f);
    if (!r) return false;
    size_t n = strlen(out);
    while (n && (out[n - 1] == '\n' || out[n - 1] == '\r' ||
                 out[n - 1] == ' ' || out[n - 1] == '\t'))
        out[--n] = '\0';
    return n > 0;
}

// Same public identifier as the receiver. Use the existing OpenSSL API
// directly so no child process or shell pipeline is needed for the handoff.
static bool phone_pubkey_hex(const char *path, char out[65]) {
    FILE *file = fopen(path, "re");
    if (!file) return false;
    EVP_PKEY *key = PEM_read_PrivateKey(file, NULL, NULL, "");
    fclose(file);
    if (!key) return false;
    unsigned char raw[32];
    size_t len = sizeof raw;
    bool ok = EVP_PKEY_base_id(key) == EVP_PKEY_ED25519 &&
              EVP_PKEY_get_raw_public_key(key, raw, &len) == 1 && len == sizeof raw;
    EVP_PKEY_free(key);
    if (!ok) return false;
    static const char hex[] = "0123456789abcdef";
    for (size_t i = 0; i < len; ++i) {
        out[2*i] = hex[raw[i] >> 4];
        out[2*i+1] = hex[raw[i] & 15];
    }
    out[64] = 0;
    return true;
}

bool rootd_receiver_id(const char *base, char device[64], char public_hex[65]) {
    char path[1024];
    if (!base || !device || !public_hex) return false;
    int n = snprintf(path, sizeof path, "%s/phone-state/device_id", base);
    if (n <= 0 || (size_t)n >= sizeof path || !read_one_line(path, device, 64)) return false;
    n = snprintf(path, sizeof path, "%s/phone-state/ed25519.pem", base);
    return n > 0 && (size_t)n < sizeof path && phone_pubkey_hex(path, public_hex);
}
