#pragma once
#include "rootd_iap2.h"
#include "mfi/mfi_identity.h"
#include <openssl/evp.h>
#include <openssl/x509.h>
#include <cstdio>
#include <cstdlib>
#include <string>
#include <unistd.h>

namespace {
struct Fixture {
    char path[64] = "/tmp/allplay-iap2-test-XXXXXX";
    std::unique_ptr<RootdMfiIdentity> identity;
    Fixture() {
        // Use a disposable key. The mock phone treats its public key as the
        // certificate payload so it can verify a signature without MFi files.
        CHECK(mkdtemp(path));
        auto *key = EVP_PKEY_Q_keygen(nullptr, nullptr, "EC", "prime256v1");
        CHECK(key);
        auto *fp = std::fopen((std::string(path) + "/identity.pk8").c_str(), "wb");
        CHECK(fp && i2d_PrivateKey_fp(fp, key) == 1 && std::fclose(fp) == 0);
        fp = std::fopen((std::string(path) + "/certificate.p7b").c_str(), "wb");
        CHECK(fp && i2d_PUBKEY_fp(fp, key) == 1 && std::fclose(fp) == 0);
        EVP_PKEY_free(key);
        identity = core::mfi::CertificateMfiIdentity::load(path, nullptr);
        CHECK(identity);
    }
    ~Fixture() {
        unlink((std::string(path) + "/identity.pk8").c_str());
        unlink((std::string(path) + "/certificate.p7b").c_str());
        rmdir(path);
    }
    void configure(const std::string &id = "fixture", bool absent = false,
                   const char *btMac = "02:00:00:00:00:01") const {
        const std::string key(64, '1');
        RootdIap2Config cfg{btMac, "127.0.0.1", "lab", "test-only",
                            id.c_str(), key.c_str(), 7000, absent ? nullptr : identity.get(), 0};
        CHECK(rootd_iap2_configure(&cfg) == !absent);
    }
};

} // namespace
