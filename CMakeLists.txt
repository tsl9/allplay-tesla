cmake_minimum_required(VERSION 3.16)
project(allplay-tesla VERSION 0.1.0 LANGUAGES C CXX)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin")

option(ALLPLAY_BUILD_PLUGIN "Build the Qt 4 AllPlayView module" ON)
option(BUILD_TESTING "Build unit tests and lab programs" OFF)

find_package(PkgConfig REQUIRED)
find_package(Threads REQUIRED)
find_package(EXPAT REQUIRED)
find_package(OpenSSL 3 REQUIRED COMPONENTS Crypto SSL)
pkg_check_modules(MEDIA REQUIRED IMPORTED_TARGET
    libavcodec>=60 libavcodec<61 libavutil>=58 libavutil<59 libswscale>=7 libswscale<8)
pkg_check_modules(CAIRO REQUIRED IMPORTED_TARGET cairo)
pkg_check_modules(OPUS REQUIRED IMPORTED_TARGET opus)
pkg_check_modules(PLAYBACK REQUIRED IMPORTED_TARGET alsa opus libswresample>=4 libswresample<5)
pkg_check_modules(XRENDER REQUIRED IMPORTED_TARGET x11 xrender)
pkg_check_modules(XCB REQUIRED IMPORTED_TARGET xcb)
pkg_check_modules(DBUS REQUIRED IMPORTED_TARGET dbus-1)

set(ALLPLAY_QTCAR_PROFILE "default" CACHE STRING "QtCar host profile")
set_property(CACHE ALLPLAY_QTCAR_PROFILE PROPERTY STRINGS default 2026.2.11 2026.2.11-full 2026.26.300.12)
set(ALLPLAY_UI_PROFILE_DIR "${CMAKE_CURRENT_LIST_DIR}/cmake")
set(ALLPLAY_HOSTED OFF)
set(ALLPLAY_QTCAR_2026_2_11 OFF)
if(ALLPLAY_QTCAR_PROFILE STREQUAL "2026.2.11" OR ALLPLAY_QTCAR_PROFILE STREQUAL "2026.2.11-full")
    set(ALLPLAY_QTCAR_2026_2_11 ON)
    set(ALLPLAY_UI_PROFILE_DIR "${ALLPLAY_UI_PROFILE_DIR}/2026.2.11")
elseif(ALLPLAY_QTCAR_PROFILE STREQUAL "2026.26.300.12")
    set(ALLPLAY_UI_PROFILE_DIR "${ALLPLAY_UI_PROFILE_DIR}/2026.26.300.12")
endif()
if(ALLPLAY_QTCAR_PROFILE STREQUAL "2026.2.11")
    # The host supplies the app registration and BlueZ. Only build the
    # display module and runtime services, without a system launcher.
    set(ALLPLAY_HOSTED ON)
    install(FILES "${ALLPLAY_UI_PROFILE_DIR}/qtcar.buildids"
                  "${ALLPLAY_UI_PROFILE_DIR}/qtcar.layout" DESTINATION compatibility/2026.2.11)
elseif(ALLPLAY_QTCAR_PROFILE STREQUAL "2026.2.11-full")
    # The full package uses the same 2026.2.11 layout and host compatibility
    # flags, but also builds the AppBox launcher injection.
    include("${CMAKE_CURRENT_LIST_DIR}/cmake/AppBoxOffsets.cmake")
    install(PROGRAMS "${CMAKE_CURRENT_LIST_DIR}/special/legacy/restart_media.sh" DESTINATION .)
    install(SCRIPT "${CMAKE_CURRENT_LIST_DIR}/cmake/InstallIdentity.cmake")
    install(FILES "${ALLPLAY_UI_PROFILE_DIR}/qtcar.buildids"
                  "${ALLPLAY_UI_PROFILE_DIR}/qtcar.layout"
                  "${ALLPLAY_UI_PROFILE_DIR}/qtcar.appbox" DESTINATION compatibility/2026.2.11)
elseif(ALLPLAY_QTCAR_PROFILE STREQUAL "default")
    include("${CMAKE_CURRENT_LIST_DIR}/cmake/AppBoxOffsets.cmake")
    install(PROGRAMS "${CMAKE_CURRENT_LIST_DIR}/special/legacy/restart_media.sh" DESTINATION .)
    install(SCRIPT "${CMAKE_CURRENT_LIST_DIR}/cmake/InstallIdentity.cmake")
elseif(ALLPLAY_QTCAR_PROFILE STREQUAL "2026.26.300.12")
    # Full package for 2026.26.300.12: its own layout, Build IDs and
    # AppBox offsets, with the same AppBox injection as the default package.
    include("${CMAKE_CURRENT_LIST_DIR}/cmake/AppBoxOffsets.cmake")
    install(PROGRAMS "${CMAKE_CURRENT_LIST_DIR}/special/legacy/restart_media.sh" DESTINATION .)
    install(SCRIPT "${CMAKE_CURRENT_LIST_DIR}/cmake/InstallIdentity.cmake")
    install(FILES "${ALLPLAY_UI_PROFILE_DIR}/qtcar.buildids"
                  "${ALLPLAY_UI_PROFILE_DIR}/qtcar.layout"
                  "${ALLPLAY_UI_PROFILE_DIR}/qtcar.appbox" DESTINATION compatibility/2026.26.300.12)
else()
    message(FATAL_ERROR "Unknown ALLPLAY_QTCAR_PROFILE: ${ALLPLAY_QTCAR_PROFILE}")
endif()

install(FILES "${CMAKE_CURRENT_LIST_DIR}/special/legacy/PROC_ICE_X_REBOOT.py" DESTINATION .)

add_subdirectory(core)
add_subdirectory(src)
if(BUILD_TESTING)
    enable_testing()
    add_subdirectory(tests)
endif()
