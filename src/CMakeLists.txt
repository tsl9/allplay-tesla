# Shared projection and input types are also used by the protocol core.
target_sources(allplay_core PRIVATE common/location.cpp common/location_link.cpp
    common/iap_projection.cpp common/iap_tunnel.cpp common/route_guidance.cpp
    common/park_classic.cpp common/park_resources.cpp common/park_protocol.cpp common/park_diagnostics.cpp)
target_include_directories(allplay_core PUBLIC "${CMAKE_CURRENT_SOURCE_DIR}/common")
target_link_libraries(allplay_core PRIVATE PkgConfig::OPUS)
add_library(adapter_address STATIC common/adapter_address.c common/hotspot.c common/radio_snapshot.c)
target_include_directories(adapter_address PUBLIC "${CMAKE_CURRENT_SOURCE_DIR}/common")

add_subdirectory(usb)
add_subdirectory(rootd)
add_subdirectory(receiver)
add_executable(carplay-view view/carplay_view.c view/settings.c rootd/rootd_devices.c rootd/rootd_state.c)
target_include_directories(carplay-view PRIVATE common rootd)
target_compile_definitions(carplay-view PRIVATE DEVICES_VIEW_ONLY ALLPLAY_PRESENT_CLOCK
    ALLPLAY_VERSION="${PROJECT_VERSION}")
target_link_libraries(carplay-view PRIVATE adapter_address PkgConfig::XRENDER PkgConfig::XCB PkgConfig::CAIRO)

set(programs allplay-rootd allplay-usb carplay-allplay carplay-view)
add_dependencies(allplay-rootd allplay-usb carplay-allplay carplay-view)
foreach(program IN LISTS programs)
    target_compile_options(${program} PRIVATE -Wall -Wextra)
endforeach()
install(TARGETS ${programs} RUNTIME DESTINATION bin)
# A repeated install into an older package must not ship the retired launcher.
install(CODE [[
    file(REMOVE "$ENV{DESTDIR}${CMAKE_INSTALL_PREFIX}/bin/carplay-supervisor")
]])

if(ALLPLAY_BUILD_PLUGIN)
    add_subdirectory(plugin)
endif()
