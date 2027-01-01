# The headers must match the Qt in the vehicle firmware. The reference build uses 4.8.7.
set(ALLPLAY_QT_VERSION "4.8.7" CACHE STRING "Qt 4 version in the vehicle firmware")
if(NOT ALLPLAY_QT_VERSION MATCHES "^4[.][0-9]+[.][0-9]+$")
    message(FATAL_ERROR "ALLPLAY_QT_VERSION must be a Qt 4 version such as 4.8.7, not \"${ALLPLAY_QT_VERSION}\"")
endif()
find_path(QT4_INCLUDE QtCore/QObject HINTS ENV QT4_INCLUDE /headers /usr/include/qt4)
if(NOT EXISTS "${QT4_INCLUDE}/QtCore/QObject" OR NOT EXISTS "${QT4_INCLUDE}/QtCore/qglobal.h")
    message(FATAL_ERROR "AllPlayView needs -DQT4_INCLUDE=/path/to/qt4 (Qt ${ALLPLAY_QT_VERSION} headers). Use -DALLPLAY_BUILD_PLUGIN=OFF for the four executables only.")
endif()
file(STRINGS "${QT4_INCLUDE}/QtCore/qglobal.h" qt_version REGEX "^# *define +QT_VERSION_STR +\"")
string(REGEX REPLACE "^[^\"]*\"([^\"]*)\".*$" "\\1" qt_version "${qt_version}")
if(NOT qt_version STREQUAL ALLPLAY_QT_VERSION)
    message(FATAL_ERROR "QT4_INCLUDE contains Qt \"${qt_version}\" headers, expected ${ALLPLAY_QT_VERSION}. Use the headers that match the vehicle firmware, or pass -DALLPLAY_QT_VERSION for another firmware.")
endif()
include("${PROJECT_SOURCE_DIR}/cmake/QtCarLayout.cmake")
include("${PROJECT_SOURCE_DIR}/cmake/QtCarBuildIds.cmake")

# Qt symbols are resolved by the host at load time.
add_library(AllPlayView MODULE carplay_qtcar.cpp layout_controller.cpp staged_update.cpp qtcar_update_checks.cpp
    geofence_filter.cpp qtcar_geofence.cpp
    qtcar_wifi_resume.cpp ../common/radio_snapshot.c
    qtcar_layers.cpp qtcar_inputs.cpp qtcar_values.cpp steering_controls.cpp
    ../common/vehicle_link.cpp ../common/vehicle_bus.cpp)
target_include_directories(AllPlayView PRIVATE ../common)
target_include_directories(AllPlayView SYSTEM PRIVATE "${QT4_INCLUDE}" "${QT4_INCLUDE}/QtCore")
target_compile_definitions(AllPlayView PRIVATE ALLPLAY_QTCAR_NATIVE DEVICES_VIEW_ONLY)
if(ALLPLAY_QTCAR_2026_2_11)
    target_compile_definitions(AllPlayView PRIVATE ALLPLAY_QTCAR_2026_2_11)
endif()
target_compile_options(AllPlayView PRIVATE -Wall -Wextra -Wpedantic)
target_link_options(AllPlayView PRIVATE -Wl,-z,relro,-z,now)
target_link_libraries(AllPlayView PRIVATE qtcar_layout qtcar_build_ids ${CMAKE_DL_LIBS}
    PkgConfig::XRENDER PkgConfig::DBUS Threads::Threads OpenSSL::Crypto)

set(app_dir "apps/AllPlayView")
set(assets "${PROJECT_SOURCE_DIR}/assets")
set(ALLPLAY_ICON_PNG "${assets}/allplay.png" CACHE FILEPATH "180x180 AllPlayView icon")
set_target_properties(AllPlayView PROPERTIES C_VISIBILITY_PRESET hidden CXX_VISIBILITY_PRESET hidden
    VISIBILITY_INLINES_HIDDEN YES LIBRARY_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/${app_dir}")
configure_file("${assets}/app.conf" "${CMAKE_BINARY_DIR}/${app_dir}/app.conf" COPYONLY)
configure_file("${ALLPLAY_ICON_PNG}" "${CMAKE_BINARY_DIR}/${app_dir}/allplay.png" COPYONLY)
# MODULE libraries must stay executable on the installed tree: XPin only
# accepts an exception for a file with at least one execute bit.
install(TARGETS AllPlayView LIBRARY DESTINATION "${app_dir}"
    PERMISSIONS OWNER_READ OWNER_WRITE OWNER_EXECUTE
                GROUP_READ GROUP_EXECUTE WORLD_READ WORLD_EXECUTE)
install(FILES "${assets}/app.conf" DESTINATION "${app_dir}")
install(FILES "${ALLPLAY_ICON_PNG}" DESTINATION "${app_dir}" RENAME allplay.png)

if(ALLPLAY_HOSTED)
    if(NOT ALLPLAY_QT_VERSION STREQUAL "4.8.7")
        message(FATAL_ERROR "The 2026.2.11 adapter requires Qt 4.8.7")
    endif()
    return()
endif()

# Native AppBox launcher injection.  These are not part of the normal four
# executables, but a fresh install needs them for allplay-rootd to register
# the app after every QtCar start.
add_executable(ptrace_call "${PROJECT_SOURCE_DIR}/special/appbox-inject/ptrace_call.c")
set_target_properties(ptrace_call PROPERTIES
    RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/inject")
install(TARGETS ptrace_call RUNTIME DESTINATION inject)

add_library(allplay_sched4 MODULE
    "${PROJECT_SOURCE_DIR}/special/appbox-inject/allplay_sched4.cpp")
if(ALLPLAY_QTCAR_2026_2_11)
    target_compile_definitions(allplay_sched4 PRIVATE ALLPLAY_QTCAR_2026_2_11)
endif()
target_include_directories(allplay_sched4 SYSTEM PRIVATE "${QT4_INCLUDE}" "${QT4_INCLUDE}/QtCore")
target_compile_options(allplay_sched4 PRIVATE -Wall -Wextra -Wpedantic)
set_target_properties(allplay_sched4 PROPERTIES
    PREFIX "" OUTPUT_NAME allplay_sched4
    CXX_VISIBILITY_PRESET hidden VISIBILITY_INLINES_HIDDEN YES
    LIBRARY_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/inject")
install(TARGETS allplay_sched4 LIBRARY DESTINATION inject
    PERMISSIONS OWNER_READ OWNER_WRITE OWNER_EXECUTE
                GROUP_READ GROUP_EXECUTE WORLD_READ WORLD_EXECUTE)

if(CMAKE_NM)
    add_custom_command(TARGET allplay_sched4 POST_BUILD
        COMMAND "${CMAKE_COMMAND}"
            -DALLPLAY_NM=${CMAKE_NM}
            -DALLPLAY_LIBRARY=$<TARGET_FILE:allplay_sched4>
            -DALLPLAY_SCHEDULE_OFFSET=${ALLPLAY_SCHEDULE_OFFSET}
            -P "${PROJECT_SOURCE_DIR}/cmake/VerifyAppBoxSchedule.cmake"
        VERBATIM)
endif()
