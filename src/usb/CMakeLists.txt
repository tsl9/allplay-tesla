# The diagnostic task must run even on a firmware that lacks rootd's libraries.
add_library(usb-export STATIC usb_export.c usb_info.c usb_source.c
    usb_output.c usb_logs.c usb_bluetooth.c)
target_include_directories(usb-export PUBLIC "${CMAKE_CURRENT_SOURCE_DIR}"
    PRIVATE ../common "${OPENSSL_INCLUDE_DIR}")
target_link_libraries(usb-export PRIVATE adapter_address)
target_compile_options(usb-export PRIVATE -Wall -Wextra -Wpedantic)
add_executable(allplay-usb allplay_usb.c usb_mounts.c)
target_include_directories(allplay-usb PRIVATE ../common)
target_link_options(allplay-usb PRIVATE -static)
target_link_libraries(allplay-usb PRIVATE usb-export crypto Threads::Threads)
