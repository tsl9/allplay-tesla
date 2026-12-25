// Optional QtCar lab adapter. The host owns the returned view.
// Private C++ ABI, no QtCar SDK. Never link Qt 5/6 into this Qt 4 process.
#include <cstdio>
#include "carplay_build.h"
#include <memory>

#if !defined(__linux__) || !defined(__x86_64__)
#error "This adapter requires the x86_64 Linux QtCar build"
#endif

#ifdef ALLPLAY_QTCAR_NATIVE
#include "qtcar_window.h"
#else
// The standalone and 6.5 adapters don't require Qt headers.
class QString {
    void *data;
public:
    static QString fromAscii(const char *, int);
    ~QString();
};
struct QRectF { double x, y, width, height; };
class DisplayView {
public:
    void autoResizeToParent(const QRectF &);
};
class AppWindow : public DisplayView {
public:
    void showControls(bool);
};
#endif
class ViewBuffer {
public:
    enum TextureCoordinates : int { TopLeft = 0 };
};
class ExternalDisplayView : public DisplayView {
public:
    enum CompositeMode : int {};
    void setCompositeMode(CompositeMode);
    void setTextureCoordinates(ViewBuffer::TextureCoordinates);
    void setAlwaysUpdateTexture(bool);
    void forceListenXDamageEvent(bool);
};
class ExternalInteractiveView : public ExternalDisplayView {
    // Confirmed via this build's sized deleting destructor.
    alignas(8) unsigned char storage[ALLPLAY_VIEW_SIZE];
public:
    ExternalInteractiveView(DisplayView *, const QString &, bool);
    ~ExternalInteractiveView();
};
static_assert(sizeof(ExternalInteractiveView) == ALLPLAY_VIEW_SIZE, "Unexpected view layout");

#if defined(ALLPLAY_QTCAR_NATIVE) && defined(QTCAR_2026_26_6_5)
#error "AllPlayView needs the native QtCar adapter"
#endif
#ifdef ALLPLAY_QTCAR_NATIVE
static constexpr char windowName[] = "AllPlayView";
#else
static constexpr char windowName[] = "CarPlayView";
#endif

// AppManager supplies AppInfo and the parent for a standard AppWindow.
extern "C" __attribute__((visibility("default")))
DisplayView *LoadPlugin(void *, DisplayView *parent) noexcept {
    Libraries libs{};
    if (!parent || !dl_iterate_phdr(check_build, &libs)) {
        std::fprintf(stderr, "%s: missing parent or incompatible QtCar libraries\n", windowName);
        return nullptr;
    }
    try {
#if defined(QTCAR_2026_26_6_5) || defined(ALLPLAY_QTCAR_NATIVE)
        // Raster QPainter cannot draw an OpenGL ES texture directly. Give
        // the external window its own layer in the host's compositor.
        constexpr bool useLayer = true;
#else
        constexpr bool useLayer = false;
#endif
        auto view = std::make_unique<ExternalInteractiveView>(
            parent, QString::fromAscii(windowName, -1), useLayer);
        view->setCompositeMode(static_cast<ExternalDisplayView::CompositeMode>(1));
#if defined(QTCAR_2026_26_6_5) || defined(ALLPLAY_QTCAR_NATIVE)
        // The offscreen producer updates a pixmap even when the rest of
        // the app window is idle. Schedule updates when its pixels change.
        view->forceListenXDamageEvent(true);
        view->setAlwaysUpdateTexture(false);
#else
        view->setAlwaysUpdateTexture(true);
#endif
#if defined(QTCAR_2026_26_6_5) || defined(ALLPLAY_QTCAR_NATIVE)
        view->setTextureCoordinates(ViewBuffer::TopLeft);
        // Let AppWindow::setContent use all 1020 rows. Only the app's own
        // header is hidden. QtCar continues to own the system bars.
        static_cast<AppWindow *>(parent)->showControls(false);
#endif
#ifndef QTCAR_2026_26_6_5
        view->autoResizeToParent({0, 0, 100, 100});
#endif
#ifdef ALLPLAY_QTCAR_NATIVE
        installAllPlayLayout(static_cast<AppWindow *>(parent), view.get(), libs.gui);
        std::fprintf(stderr, "%s: external layer, XDamage, no app header\n", windowName);
#endif
        return view.release();
    } catch (...) {
        std::fprintf(stderr, "%s: view creation failed\n", windowName);
        return nullptr;
    }
}
