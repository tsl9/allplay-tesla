add_library(rootd-iap2 STATIC rootd_iap2.cpp)
target_link_libraries(rootd-iap2 PUBLIC allplay_core)
add_library(rootd-devices STATIC rootd_devices.c)
target_link_libraries(rootd-devices PUBLIC adapter_address PkgConfig::DBUS)
add_library(rootd-adapter STATIC rootd_adapter.c rootd_front_guard.c rootd_front_idle.c rootd_front_store.c
    rootd_front_image.c rootd_front_patch.c rootd_bluetooth_log.c)
target_link_libraries(rootd-adapter PUBLIC rootd-devices PRIVATE EXPAT::EXPAT)
add_library(rootd-bluetooth STATIC rootd_bluetooth.c rootd_profile.c rootd_pairing.c
    rootd_reconnect.c rootd_phones.c rootd_discovery.c)
target_link_libraries(rootd-bluetooth PUBLIC rootd-devices rootd-iap2 Threads::Threads)
foreach(target IN ITEMS rootd-iap2 rootd-devices rootd-adapter rootd-bluetooth)
    target_compile_options(${target} PRIVATE -Wall -Wextra -Wpedantic)
endforeach()

add_executable(allplay-rootd allplay_rootd.c rootd_service.c rootd_receiver_id.c rootd_state.c rootd_control.c rootd_domain.c
    rootd_ap.c rootd_ap_dhcp.c rootd_ap_filter.c rootd_ap_supplicant.c
    rootd_mfi.cpp rootd_mfi_channel.cpp mfi_device.cpp
    rootd_input_peers.c rootd_wifi.c rootd_firewall.c rootd_net.c rootd_sim_share.c
    rootd_rebootguard.c)
target_link_libraries(allplay-rootd PRIVATE rootd-adapter rootd-bluetooth OpenSSL::Crypto)
if(ALLPLAY_HOSTED)
    target_compile_definitions(allplay-rootd PRIVATE ALLPLAY_HOSTED)
else()
    target_sources(allplay-rootd PRIVATE rootd_restore.c rootd_front_load.c)
    target_link_libraries(allplay-rootd PRIVATE allplay_appbox_offsets)
endif()
