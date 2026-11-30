vcpkg_from_github(
    OUT_SOURCE_PATH SOURCE_PATH
    REPO rockchip-linux/mpp
    REF 9b56348cc61393c84662e6d6dd78feae67773a36
    SHA512 91ab794583e1c3a6cfa0e6bf6ea45048903d298ce4ce08cc63d626636dfacd177a47e6e4c830996345a4576d8043976a5557eaee2cc7ae6b985fbe2a94e0cc21
)

vcpkg_cmake_configure(
    SOURCE_PATH "${SOURCE_PATH}"
    # MPP's VP9 tables collide with the libvpx symbols used for software video.
    OPTIONS -DBUILD_TEST=OFF -DENABLE_VP9D=OFF
)
vcpkg_cmake_install()

# MPP's CMake project installs both library kinds even with BUILD_SHARED_LIBS=OFF.
file(GLOB SHARED_LIBRARIES "${CURRENT_PACKAGES_DIR}/lib/*.so*" "${CURRENT_PACKAGES_DIR}/debug/lib/*.so*")
file(REMOVE ${SHARED_LIBRARIES})
file(REMOVE "${CURRENT_PACKAGES_DIR}/lib/pkgconfig/rockchip_vpu.pc"
            "${CURRENT_PACKAGES_DIR}/debug/lib/pkgconfig/rockchip_vpu.pc")
file(REMOVE_RECURSE "${CURRENT_PACKAGES_DIR}/debug/include" "${CURRENT_PACKAGES_DIR}/debug/share")
vcpkg_fixup_pkgconfig()
vcpkg_install_copyright(FILE_LIST "${SOURCE_PATH}/LICENSES/Apache-2.0" "${SOURCE_PATH}/LICENSES/MIT")
