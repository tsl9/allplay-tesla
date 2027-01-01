// Test QtCar's private Qt 4 ABI in a separate Xvfb application in a disposable
// container, never part of the plugin. No QtCar process or vehicle services.
#include <QtCore/QDir>
#include <QtCore/QElapsedTimer>
#include <QtCore/QFile>
#include <QtCore/QHash>
#include <QtCore/QPointer>
#include <QtCore/QRect>
#include <QtCore/QSharedPointer>
#include <QtGui/QApplication>
#include <QtGui/QImage>
#include "qtcar_inputs.h"
#include "driver_alerts.h"
#include "qtcar_window.h"
#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include "layout_preferences.h"
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <dlfcn.h>
#include <unistd.h>
#include <vector>

class TThreadManager {
public:
    static TThreadManager *instance();
    void finalize();
};
class DataValueManager {
public:
    static DataValueManager *instance();
    void processPendingChanges();
    void prefinalize();
    void finalize();
};
enum force_int : int {};
class BoolDataValue {
public:
    BoolDataValue(const QString &, force_int, bool);
    BoolDataValue(const QString &, force_int, bool, const bool &);
    ~BoolDataValue();
};
class RealDataValue {
public:
    RealDataValue(const QString &, force_int, bool, const double &);
    ~RealDataValue();
};
class IntDataValue {
public:
    IntDataValue(const QString &, force_int, bool, const int &);
    ~IntDataValue();
};
class StringDataValue {
public:
    StringDataValue(const QString &, force_int, bool);
    ~StringDataValue();
};

// Reserve opaque storage for the constructors exported by this specific
// build. The fixture does not read fields of firmware objects.
struct Opaque { alignas(64) unsigned char bytes[65536]; };
class Skin : private Opaque { public: Skin(); ~Skin(); };
class SkinManager : private Opaque { public: SkinManager(); ~SkinManager(); };
extern Skin *theSkin;
extern SkinManager *theSkinManager;
class StyleManager {
public:
    static StyleManager *instance();
    void initialize();
};
class UIMarkupLibrary {
public:
    class Error;
    enum ViewInstanceFromTemplateBehavior : int {};
    static UIMarkupLibrary *instance();
    void loadToLibrary(const QString &, Error *);
    DisplayView *createInstanceFromTemplate(const QString &, const QString &, DisplayView *,
                                            ViewInstanceFromTemplateBehavior);
};
class PopupView { public: bool isPopupActive(); };
// Keep native template construction and layout. The final notification
// normally reads the vehicle's update metadata and contacts its updater.
class SoftwareUpdatePopup { public: void onUIMarkupViewCreateFinished(); };
void SoftwareUpdatePopup::onUIMarkupViewCreateFinished() {}

// Exercise the real 200.11 scanner methods without constructing an
// updater, scheduling anything or registering listeners. These methods
// use the QObject for logging and the staged metadata hash at +0x38.
class SoftwareUpdateManager : public QObject {
    char unused[0x38 - sizeof(QObject)] = {};
    QHash<QString, QString> metadata;
public:
    static SoftwareUpdateManager *instance();
    void checkForStagedIndicatorFile();
    void stagedFolderChanged();
    void startupChecks();
    void checkForGoStagedIndicatorFile();
    bool checkNeedToConfirmNewUpdate();
};
SoftwareUpdateManager *SoftwareUpdateManager::instance() {
    static SoftwareUpdateManager fixture;
    return &fixture;
}
// Keep the startup scan, omit the installation and scheduling branches.
void SoftwareUpdateManager::checkForGoStagedIndicatorFile() {}
bool SoftwareUpdateManager::checkNeedToConfirmNewUpdate() { return false; }

// Run the original panel-shown callback and its request decision. Only
// the two child views read by that decision are needed. Count a would-be
// network request instead of creating a downloader in the fixture.
struct VersionInfoAndReleaseNotes {
    char unused[0x890];
    DisplayView *checking;
    char padding[0x18];
    DisplayView *download;
    int requests = 0, refreshes = 0;
    void onAboutControlsPanelShown();
    void requestCurrentServiceFirmware();
    void updateVersionStatus();
    void updateMainVersion();
};
void VersionInfoAndReleaseNotes::requestCurrentServiceFirmware() {
    ++requests;
    checking->show(false);
}
void VersionInfoAndReleaseNotes::updateVersionStatus() {}
void VersionInfoAndReleaseNotes::updateMainVersion() { ++refreshes; }

class ExternalDisplayView : public DisplayView {
public:
    bool windowMatches(Window, Display *);
    Window findX11Window(Window);
    void setExternalWindowHandle(Window);
};
class ExternalInteractiveView : public ExternalDisplayView {};
class DisplayDevice {
public:
    DisplayView *viewAtPoint(QPoint);
};
enum TouchState : int { TouchDown = 1, TouchMove = 2, TouchUp = 3 };
class TouchDevice {
public:
    void setConsiderDisplayState(bool);
    void doTouchEvent(int, TouchState, QPoint);
    DisplayView *getView(int) const;
};
extern TouchDevice *theTouchDevice;
namespace X11Utils { Display *display(); }
class AppInfo;
class AppWidget;
class AppView;
class CenterDisplay {
    alignas(64) unsigned char storage[512 * 1024];
public:
    enum DismissBehavior : int { Standard = 7 };
    CenterDisplay(int, int);
    ~CenterDisplay();
    void discoverApps(bool);
    void loadAppLauncher();
    void addAppView(AppWindow *, AppWidget *);
};
class AppManager : private Opaque {
public:
    AppManager(CenterDisplay *);
    ~AppManager();
    void discoverApps(const QString &, bool);
    int getAppCount();
    AppInfo *getApp(const QString &);
    AppWindow *getAppWindow(const QString &, bool);
};
class AppViewManagerCoriander : private Opaque {
public:
    AppViewManagerCoriander();
    ~AppViewManagerCoriander();
    AppWindow *getAppWindow(const QString &);
    AppView *appByName(const QString &);
    AppView *activeApp();
    bool currentAppExpanded();
};
// The standalone host has no foreground manager driving app transitions.
static AppView *foreground = nullptr;
AppView *AppViewManagerCoriander::activeApp() { return foreground; }
bool AppViewManagerCoriander::currentAppExpanded() { return foreground != nullptr; }
extern CenterDisplay *theCenterDisplay;
extern AppManager *theAppManager;
extern AppViewManagerCoriander *theAppViewManager;
class AppLauncherInfo {
public:
    static QSharedPointer<AppLauncherInfo> makeApp(AppView *, CenterDisplay::DismissBehavior);
    void setIconFilepath(const QString &);
};
class AppLauncher {
public:
    void addLauncher(QSharedPointer<AppLauncherInfo>, bool);
    void removeLauncherByName(const QString &);
    QSharedPointer<const AppLauncherInfo> getLauncherInfo(const QString &);
    void setLauncherAvailable(const QString &);
    void updateVisibleIcons();
    bool isShowingAppInBars(const QString &);
};

// Launcher icons normally register badges with the driver's profile. The
// fixture has no profile or vehicle keys. Count actual icon creations here
// while leaving the launcher, its icons and their availability logic native.
class AppLauncherIcon;
class BreadcrumbManager {
public:
    static BreadcrumbManager *instance();
    void registerNewLauncherIcon(QSharedPointer<AppLauncherIcon> &);
    int icons = 0;
};
BreadcrumbManager *BreadcrumbManager::instance() {
    static BreadcrumbManager badges;
    return &badges;
}
void BreadcrumbManager::registerNewLauncherIcon(QSharedPointer<AppLauncherIcon> &) {
    ++icons;
}

static void require(bool ok, const char *what) {
    if (!ok) {
        std::fprintf(stderr, "FAIL %s\n", what);
        std::exit(1);
    }
}

// The standalone UI libraries expect the main executable to own the data
// model. Supply empty Qt objects, not live data or a vehicle connection.
class EmptyModel {
    std::vector<BoolDataValue *> flags;
    std::vector<IntDataValue *> numbers;
    std::vector<StringDataValue *> text;
public:
    EmptyModel() {
        FILE *f = std::fopen("/tmp/qtcar-host/model", "r");
        require(f, "missing test model");
        char key[256];
        while (std::fscanf(f, "%255s", key) == 1) {
            void *storage = dlsym(RTLD_DEFAULT, key);
            require(storage, key);
            const QString id = QString("lab/") + key;
            if (!std::strcmp(key,"GUI_activeAppView") || !std::strcmp(key,"GUI_showKeyboardForApp") ||
                !std::strcmp(key,"GUI_visibleAlerts") ||
                !std::strcmp(key,"GUI_navVehicleCountry") || !std::strcmp(key,"GUI_seenGames") ||
                !std::strcmp(key,"GUI_locale") || !std::strcmp(key,"GUI_browserLocale") ||
                !std::strcmp(key,"GUI_bottomBarFavoriteApps") || !std::strcmp(key,"GUI_softwareUpdateVersion") ||
                !std::strncmp(key,"GUI_mostRecentlyUsed",20))
                text.push_back(new(storage) StringDataValue(id, force_int(1), false));
            else if (!std::strcmp(key, "GUI_allReady"))
                flags.push_back(new(storage) BoolDataValue(id, force_int(1), false, true));
            else if (!std::strcmp(key, "GUI_softwareUpdateDuration") ||
                     !std::strcmp(key, "GUI_softwareUpdateProgram"))
                numbers.push_back(new(storage) IntDataValue(id, force_int(1), false, 0));
            else if (!std::strcmp(key, allplay::UpdatePromptSuppression::key) ||
                     !std::strcmp(key, "GUI_softwareUpdateScheduled") ||
                     !std::strcmp(key, "GUI_softwareUpdateAutoScheduled") ||
                     !std::strcmp(key, "GUI_softwareUpdateInProgress") ||
                     !std::strcmp(key, "GUI_softwareUpdateGatewayInProgress") ||
                     !std::strcmp(key, "GUI_softwareUpdateUndismissable"))
                flags.push_back(new(storage) BoolDataValue(id, force_int(1), false, false));
            else
                flags.push_back(new(storage) BoolDataValue(id, force_int(1), false));
        }
        std::fclose(f);
    }
    ~EmptyModel() {
        for (auto *v : numbers) v->~IntDataValue();
        for (auto *v : flags) v->~BoolDataValue();
        for (auto *v : text) v->~StringDataValue();
    }
};

template<class T> static T *child(void *owner, const char *className) {
    for (QObject *obj : reinterpret_cast<QObject *>(owner)->children())
        if (obj->inherits(className)) return reinterpret_cast<T *>(obj);
    return nullptr;
}

// Record only the final audio service requests in this disposable host.
// Run the firmware's own alert slot and scene audio methods before/after binding.
static std::vector<int> chimeRequests;
class Audio {
public:
    static Audio *proxy();
    void asyncPlayForwardCollisionWarningChime(const int &, void *, bool);
};
Audio *Audio::proxy() {
    static Audio sink;
    return &sink;
}
void Audio::asyncPlayForwardCollisionWarningChime(const int &mode, void *, bool) {
    chimeRequests.push_back(mode);
}
class ChimeManager {
    char unused[0x18] = {};
    Audio *audio = Audio::proxy();
public:
    static ChimeManager *instance();
};
ChimeManager *ChimeManager::instance() {
    static ChimeManager manager;
    return &manager;
}
class DataValue {
public:
    void setValue(const QVariant &, bool);
};
class ForwardCollisionChime {
public:
    ForwardCollisionChime();
    ~ForwardCollisionChime();
};
class QtCarSceneAudio {
public:
    void playForwardCollisionWarningChimeRepeatedly();
    void playForwardCollisionWarningChimeOnce();
    void stopForwardCollisionWarningChime();
};

static void waitForWidth(DisplayView *content, int width) {
    QElapsedTimer timer;
    timer.start();
    while (content->size().width() != width && timer.elapsed() < 2400) {
        usleep(10000);
        QCoreApplication::processEvents();
    }
    require(content->size().width() == width, "driver alert layout width");
}

static void sampleIndicator(const char *key, int code) {
    auto *value = allplay::findQtCarValue(key);
    require(value, key);
    reinterpret_cast<DataValue *>(value)->setValue(QVariant(code), false);
    DataValueManager::instance()->processPendingChanges();
    auto current = allplay::readQtCarValue(key);
    require(current.type() == QVariant::Int && current.toInt() == code, key);
}

// The plugin flushes the layout on a different X connection. The content
// can already be narrow while this connection still sees the wide property.
// Check the button on the first matching width, without waiting for it to enable.
static unsigned long publishedFlagsForWidth(unsigned width) {
    Display *display = X11Utils::display();
    const Window root = DefaultRootWindow(display);
    const Atom layout = XInternAtom(display, ALLPLAY_LAYOUT_ATOM, False);
    for (int i = 0; i < 40; ++i) {
        Atom type;
        int format;
        unsigned long count, extra;
        unsigned char *data = nullptr;
        require(XGetWindowProperty(display, root, layout, 0, 3, False, XA_CARDINAL,
                                   &type, &format, &count, &extra, &data) == Success &&
                type == XA_CARDINAL && format == 32 && count == 3 && !extra && data, "warning layout");
        const auto *values = reinterpret_cast<unsigned long *>(data);
        const auto publishedWidth = values[0], flags = values[2];
        XFree(data);
        if (publishedWidth == width) return flags;
        usleep(5000);
    }
    require(false, "layout width publication");
    return 0;
}

static void expandDuringWarning(DisplayView *content) {
    require(publishedFlagsForWidth(1180) & ALLPLAY_CAN_EXPAND, "expand button during warning");
    Display *display = X11Utils::display();
    const Window root = DefaultRootWindow(display);
    const unsigned long expand = ALLPLAY_EXPAND;
    XChangeProperty(display, root, XInternAtom(display, ALLPLAY_REQUEST_ATOM, False),
                    XA_CARDINAL, 32, PropModeAppend, reinterpret_cast<const unsigned char *>(&expand), 1);
    XSync(display, False);
    waitForWidth(content, 1920);
    QElapsedTimer timer;
    timer.start();
    while (timer.elapsed() < 350) {
        usleep(10000);
        QCoreApplication::processEvents();
        require(content->size().width() == 1920, "same warning must not shrink again");
    }
}

static void checkWheelWarning(DisplayView *content) {
    // Clear the manually expanded reminder and trigger it again before
    // Qt processes another layout pass.
    sampleIndicator(allplay::driver_alerts::handsOn, 1);
    sampleIndicator(allplay::driver_alerts::handsOn, 3);
    waitForWidth(content, 1180);
    auto *app = foreground;
    foreground = nullptr;
    QElapsedTimer timer;
    timer.start();
    while (timer.elapsed() < 1000) {
        usleep(10000);
        QCoreApplication::processEvents();
    }
    sampleIndicator(allplay::driver_alerts::handsOn, 1);
    QCoreApplication::processEvents();
    foreground = app;
    timer.restart();
    waitForWidth(content, 1920);
    require(timer.elapsed() >= 1000, "wheel warning restore delay");
    std::fputs("PASS wheel warning restore after foreground loss\n", stderr);
}

static void checkCollisionChime(DisplayView *content = nullptr) {
    auto *indicator = allplay::findQtCarValue(allplay::driver_alerts::forwardCollision);
    require(indicator, "FCW indicator");
    Opaque storage;
    auto *chime = new(&storage) ForwardCollisionChime();
    // The empty host has no camera configuration. Connect the native slot
    // explicitly if the model-specific constructor did not already do so.
    QObject::connect(indicator, SIGNAL(valueChanged(DataValue*)),
                     reinterpret_cast<QObject *>(chime), SLOT(forwardCollisionWarningChanged()),
                     Qt::UniqueConnection);
    auto sample = [](int code) {
        sampleIndicator(allplay::driver_alerts::forwardCollision, code);
        QCoreApplication::processEvents();
    };
    if (content) waitForWidth(content, 1920);
    sample(0);
    chimeRequests.clear();
    QtCarSceneAudio scene;
    scene.playForwardCollisionWarningChimeRepeatedly();
    sample(6); // LeadVehicle
    if (content) {
        waitForWidth(content, 1180);
        require(publishedFlagsForWidth(1180) & ALLPLAY_CAN_EXPAND, "expand button during FCW");
    }
    require(chimeRequests == std::vector<int>({0, 1}), "native FCW request on warning");
    QElapsedTimer clear;
    clear.start();
    sample(0);
    if (content) {
        waitForWidth(content, 1920);
        require(clear.elapsed() >= 1000, "FCW restore delay");
        require(publishedFlagsForWidth(1920) & ALLPLAY_WIDE, "full width after FCW");
        require(chimeRequests == std::vector<int>({0, 1}), "no stop during FCW layout changes");
        std::fputs("PASS FCW shrink and delayed restore without stopping chime\n", stderr);
        sampleIndicator(allplay::driver_alerts::handsOn, 3);
        waitForWidth(content, 1180);
        expandDuringWarning(content);
        std::fputs("PASS manual expand held during wheel warning\n", stderr);
    }
    // A short alert can clear before Qt dispatches the next layout refresh.
    sampleIndicator(allplay::driver_alerts::forwardCollision, 6);
    sample(0);
    if (content) {
        waitForWidth(content, 1180);
        waitForWidth(content, 1920);
        std::fputs("PASS short FCW between layout refreshes\n", stderr);
    }
    require(chimeRequests == std::vector<int>({0, 1, 1}), "native short FCW request");
    chime->~ForwardCollisionChime();
    scene.stopForwardCollisionWarningChime();
    scene.playForwardCollisionWarningChimeOnce();
    require(chimeRequests == std::vector<int>({0, 1, 1, -1, 1}), "native FCW audio sequence");
    std::fputs("PASS native FCW chime requests\n", stderr);
}

// Only this isolated host supplies test frames and adds/removes alerts.
class VizClient {
public:
    static VizClient *instance();
    void readDirect(const unsigned char *, unsigned int);
};
class AlertData;
class AlertLib {
public:
    static AlertLib *instance();
    const AlertData *dataForAlert(const QString &);
};
class AlertList {
public:
    static AlertList *instance();
    void alertAddedByVehicle(const AlertData *);
    void alertClearedByVehicle(const AlertData *);
};

static void sampleVisualCollision(bool active) {
    // APVZ root at 64, vtable at 8. No chime, DAS sample or cluster text.
    unsigned char frame[72] = {64, 0, 0, 0, 'A', 'P', 'V', 'Z', 56, 0, 8, 0};
    frame[8 + 0x36] = 4;
    frame[64] = 56;
    frame[68] = active;
    VizClient::instance()->readDirect(frame, sizeof(frame));
}

static void checkVisualCollision(DisplayView *content) {
    waitForWidth(content, 1920);
    const auto before = chimeRequests;
    sampleVisualCollision(false);
    sampleVisualCollision(true);
    waitForWidth(content, 1180);
    expandDuringWarning(content);
    const auto *event = AlertLib::instance()->dataForAlert("APP_w260_collisionWarningEvent");
    require(event, "FCW event in native alert library");
    auto *alerts = AlertList::instance();
    alerts->alertAddedByVehicle(event);
    sampleVisualCollision(false);
    QCoreApplication::processEvents();
    require(content->size().width() == 1920, "same FCW event after manual expansion");
    // Re-arm even while a previous event is still on the list. The full
    // on/off pulse occurs before the layout controller runs again.
    sampleVisualCollision(true);
    sampleVisualCollision(false);
    waitForWidth(content, 1180);
    alerts->alertClearedByVehicle(event);
    waitForWidth(content, 1920);
    std::fputs("PASS visual FCW without cluster text and short repeat after manual expand\n", stderr);

    alerts->alertAddedByVehicle(event);
    waitForWidth(content, 1180);
    require(publishedFlagsForWidth(1180) & ALLPLAY_CAN_EXPAND, "expand during APP_w260");
    QElapsedTimer timer;
    timer.start();
    while (timer.elapsed() < 1100) {
        usleep(10000);
        QCoreApplication::processEvents();
        require(content->size().width() == 1180, "wait for FCW event clear");
    }
    timer.restart();
    alerts->alertClearedByVehicle(event);
    waitForWidth(content, 1920);
    require(timer.elapsed() >= 1000, "FCW event restore delay");
    require(chimeRequests == before, "visual FCW must leave native audio requests alone");
    std::fputs("PASS APP_w260 alone, delayed restore and unchanged chime requests\n", stderr);
}

static void checkFixedSize(DisplayView *content) {
    Display *display = X11Utils::display();
    const Window root = DefaultRootWindow(display);
    const Atom fixed = XInternAtom(display, ALLPLAY_FIXED_SIZE_ATOM, False);
    const unsigned long enabled = 1;
    sampleVisualCollision(true);
    waitForWidth(content, 1180);
    XChangeProperty(display, root, fixed, XA_CARDINAL, 32, PropModeReplace,
                    reinterpret_cast<const unsigned char *>(&enabled), 1);
    XSync(display, False);
    waitForWidth(content, 1920);
    sampleVisualCollision(false);
    sampleIndicator(allplay::driver_alerts::handsOn, 3);
    sampleVisualCollision(true);
    checkCollisionChime();
    QElapsedTimer timer;
    timer.start();
    while (timer.elapsed() < 350) {
        usleep(10000);
        QCoreApplication::processEvents();
        require(content->size().width() == 1920, "fixed size during wheel and FCW warnings");
    }
    XDeleteProperty(display, root, fixed);
    XSync(display, False);
    waitForWidth(content, 1180);
    sampleIndicator(allplay::driver_alerts::handsOn, 1);
    sampleVisualCollision(false);
    waitForWidth(content, 1920);
    std::fputs("PASS fixed size during FCW and wheel warnings, adaptive sizing restored\n", stderr);
}

// Only the normal notification stack at +0x10 is used by this 200.11 slot.
// Exercise the native add/remove path without vehicle data.
class ClusterNotificationsController : public QObject {
public:
    ClusterNotifications *normal;
    void drivableSpaceFCWNotification(bool);
};

static void checkCollisionNotification(DisplayView *parent) {
    Opaque storage;
    ClusterNotificationsController controller;
    controller.normal = new(&storage) ClusterNotifications(parent, ClusterNotifications::ClusterType(0));
    auto *found = allplay::findClusterNotifications(reinterpret_cast<QObject *>(parent));
    require(found && found == reinterpret_cast<QObject *>(controller.normal), "native notification stack");
    require(!allplay::hasCollisionNotification(found), "no collision notification");
    controller.drivableSpaceFCWNotification(true);
    require(allplay::hasCollisionNotification(found), "visible collision notification");
    controller.drivableSpaceFCWNotification(false);
    require(!allplay::hasCollisionNotification(found), "cleared collision notification");
    controller.normal->~ClusterNotifications();
    std::fputs("PASS native forward collision notification shown and cleared\n", stderr);
}

static void checkScheduler(DisplayView *center, Display *display, Window source) {
    Opaque spinner, download;
    VersionInfoAndReleaseNotes panel{};
    panel.checking = new(&spinner) DisplayView(center, nullptr);
    panel.download = new(&download) DisplayView(center, nullptr);
    panel.checking->show(false);
    panel.download->show(false);
    panel.onAboutControlsPanelShown();
    require(panel.requests == 1 && panel.refreshes == 1, "native automatic version query");

    // A fresh tmpfs belongs only to this disposable test container.
    auto marker = [](const QString &updater, const QByteArray &data) {
        QDir spool("/var/spool");
        require(spool.mkdir(updater) && spool.cd(updater) && spool.mkdir("staged"), "empty spool");
        QFile file(spool.filePath("staged/test"));
        require(file.open(QIODevice::WriteOnly) && file.write(data) == data.size(), "test marker");
        return file.fileName();
    };
    auto *manager = SoftwareUpdateManager::instance();
    auto available = [] { return allplay::readQtCarValue("GUI_softwareUpdateAvailable").toBool(); };
    auto map = [] { return allplay::readQtCarValue("GUI_mapUpdateAvailable").toBool(); };
    const auto zen = marker("zen-updater", "map=false\n");
    const auto gadget = marker("gadget-updater", "map=true\n");
    manager->checkForStagedIndicatorFile();
    require(available() && !map(), "native staged software before relay");
    auto *device = reinterpret_cast<DisplayDevice *>(center);
    const QPoint point(1040, 480);
    auto *target = device->viewAtPoint(point);
    require(target, "touch target before scheduler");
    auto *library = UIMarkupLibrary::instance();
    library->loadToLibrary("../assets/uiml/software_update.uiml", nullptr);
    const Atom atom = XInternAtom(display, ALLPLAY_OTA_ATOM, False);
    const Window root = DefaultRootWindow(display);
    unsigned long report[] = {source, 1, allplay_boot_seconds()};
    XChangeProperty(display, root, atom, XA_CARDINAL, 32, PropModeReplace,
                    reinterpret_cast<unsigned char *>(report), 3);
    XSync(display, False);
    auto *view = library->createInstanceFromTemplate("SoftwareUpdateScheduler",
        "SoftwareUpdateSchedulerPopup", center, UIMarkupLibrary::ViewInstanceFromTemplateBehavior(1));
    QPointer<QObject> guard(reinterpret_cast<QObject *>(view));
    auto *popup = reinterpret_cast<PopupView *>(view);
    // Do not process events until both assertions have sampled the first frame.
    require(guard && popup->isPopupActive() && !view->isVisible(view), "scheduler before first paint");
    view->show(true);
    require(!view->isVisible(view), "scheduler re-show before first paint");
    QCoreApplication::processEvents();
    require(!guard || !popup->isPopupActive(), "scheduler released native popup stack");
    require(device->viewAtPoint(point) == target, "scheduler restored touch target");
    require(!available() && map(), "hidden software continues to the staged map");
    require(QFile::exists(zen) && QFile::exists(gadget), "preserved markers");
    require(QFile::remove(gadget), "remove fixture map");
    manager->startupChecks();
    require(!available() && !map(), "automatic startup scan in first spool");
    require(QFile::rename(zen, gadget), "move fixture to second spool");
    manager->stagedFolderChanged();
    require(!available() && !map(), "automatic staged scan in second spool");
    panel.onAboutControlsPanelShown();
    panel.onAboutControlsPanelShown();
    require(panel.requests == 1 && panel.refreshes == 3 && !panel.checking->isVisible(panel.checking),
            "skip repeated queries, still refresh installed version");
    auto waitFor = [](auto ready) {
        QElapsedTimer wait;
        wait.start();
        while (!ready() && wait.elapsed() < 1200) {
            usleep(10000);
            QCoreApplication::processEvents();
        }
        return ready();
    };
    XDeleteProperty(display, root, atom);
    XSync(display, False);
    require(waitFor(available) && !map(), "native staged software restored when relay stops");
    panel.onAboutControlsPanelShown();
    require(panel.requests == 2 && panel.refreshes == 4, "native version query restored");

    // Replace the update during suppression. A stale relay must restore
    // the new file's type, not the cached software flag.
    report[2] = allplay_boot_seconds();
    XChangeProperty(display, root, atom, XA_CARDINAL, 32, PropModeReplace,
                    reinterpret_cast<unsigned char *>(report), 3);
    XSync(display, False);
    require(waitFor([&] { return !available(); }), "filter enabled again");
    QFile replacement(gadget);
    require(replacement.open(QIODevice::WriteOnly) && replacement.write("map=true\n") == 9,
            "replace hidden software with map");
    replacement.close();
    report[2] -= 3;
    XChangeProperty(display, root, atom, XA_CARDINAL, 32, PropModeReplace,
                    reinterpret_cast<unsigned char *>(report), 3);
    XSync(display, False);
    require(waitFor(map) && !available(), "expired relay rescanned current marker");
    panel.onAboutControlsPanelShown();
    require(panel.requests == 3 && panel.refreshes == 5, "expired relay restores automatic query");
    panel.download->~DisplayView();
    panel.checking->~DisplayView();
    XDeleteProperty(display, root, atom);
    XSync(display, False);
    std::fputs("PASS software page automatic version query filtered and restored\n", stderr);
    std::fputs("PASS startup and folder-change scans filtered, map preserved and native scan restored\n", stderr);
    std::fputs("PASS update scheduler hidden before layout returns and dismissed afterwards\n", stderr);
}

static void exercise(Window source, const QString &scenario) {
    // Use the exact host constructors, registry, and typed variant readers.
    // Nothing from the real vehicle is loaded into this model.
    {
        Opaque b, r, i;
        auto *night = new(&b) BoolDataValue("lab/Night", force_int(1), false, true);
        auto *speed = new(&r) RealDataValue("lab/Speed", force_int(1), false, 12.125);
        auto *count = new(&i) IntDataValue("lab/Satellites", force_int(1), false, 9);
        require(allplay::readQtCarValue("lab/Night").toBool(), "Boolean input");
        require(allplay::readQtCarValue("lab/Speed").toDouble() == 12.125, "Real input");
        require(allplay::readQtCarValue("lab/Satellites").toInt() == 9, "Integer input");
        require(!allplay::readQtCarValue("lab/Missing").isValid(), "Missing input");
        count->~IntDataValue();
        speed->~RealDataValue();
        night->~BoolDataValue();
    }
    // Use the host's actual reminder flag with no updater or vehicle.
    // A second view must not undo the suppression it found on entry.
    {
        using allplay::UpdatePromptSuppression;
        auto suppressed = [] {
            const auto value = allplay::readQtCarValue(UpdatePromptSuppression::key);
            require(value.userType() == qMetaTypeId<bool>(), "update reminder flag");
            return value.toBool();
        };
        UpdatePromptSuppression first, second;
        require(!suppressed(), "initial update reminder");
        first.sync(true);
        require(suppressed(), "suppress update reminder");
        second.sync(true);
        second.sync(false);
        require(suppressed(), "preserve existing suppression");
        first.sync(false);
        require(!suppressed(), "restore update reminder");
    }
    // No live samples. The typed reader must recognize each host enum
    // and preserve the initial invalid state instead of inventing a level.
    auto checkIndicator = [](const char *key, const char *type) {
        auto *indicator = allplay::findQtCarValue(key);
        require(indicator && indicator->inherits(type), key);
        const char *issue = nullptr;
        const QVariant value = allplay::readQtCarValue(key, &issue);
        require(!issue && !value.isValid(), key);
    };
    checkIndicator(allplay::driver_alerts::handsOn, "AutopilotHandsOnStateDataValue");
    checkIndicator(allplay::driver_alerts::forwardCollision, "CollisionWarningDataValue");
    checkIndicator(allplay::driver_alerts::distraction, "ADDWSystemStatusDataValue");
    checkIndicator(allplay::driver_alerts::drowsiness, "DDAWSystemStatusDataValue");
    Skin skin;
    SkinManager skins;
    theSkin = &skin;
    theSkinManager = &skins;
    StyleManager::instance()->initialize();
    CenterDisplay center(1920, 1200);
    theCenterDisplay = &center;
    AppManager apps(&center);
    theAppManager = &apps;
    const QString name("AllPlay");
    if (source) checkCollisionChime();
    // Compare fresh processes. Explicit directory selection belongs solely
    // to this independent test host. It is not a QtCar command-line option.
    const bool direct = scenario == "explicit-tmp";
    const bool rescan = scenario == "tmp-rescan";
    if (direct) apps.discoverApps("/tmp", false);
    else center.discoverApps(false);
    const bool found = apps.getApp(name);
    std::fprintf(stderr, "case=%s discovery count=%d AllPlay=%d\n",
                 qPrintable(scenario), apps.getAppCount(), found);
    require(bool(apps.getApp("Image Viewer")) == !direct && !apps.getApp("Nav Test"),
            "reference manifests");
    require(!apps.getApp("AllPlayView"), "lookup must use app name");
    const bool expectInitially = direct || scenario == "registered";
    require(found == expectInitially && apps.getAppCount() == (direct ? 1 : expectInitially ? 8 : 7),
            "unexpected initial discovery");
    if (scenario == "center-refresh") {
        // Run the normal center-display refresh without passing it a path.
        // Move the very same app between isolated fixture directories so the
        // only difference is the location after the initial discovery.
        require(!source && !std::rename("/tmp/qtcar-host/staged", "/tmp/AllPlayView"),
                "stage app in disposable test directory");
        for (bool inTree : {false, true}) {
            if (inTree)
                require(!std::rename("/tmp/AllPlayView", "../apps/AllPlayView"),
                        "stage app in fixture's UI tree");
            for (int attempt = 1; attempt <= 2; ++attempt) {
                center.discoverApps(true);
                std::fprintf(stderr, "center refresh location=%s attempt=%d count=%d AllPlay=%d stock=%d\n",
                             inTree ? "UI/apps" : "/tmp", attempt, apps.getAppCount(),
                             !!apps.getApp(name), !!apps.getApp("Image Viewer"));
                require(apps.getApp("Image Viewer") && bool(apps.getApp(name)) == inTree &&
                        apps.getAppCount() == (inTree ? 8 : 7), "default refresh mismatch");
            }
        }
        return;
    }
    if (scenario == "tmp-default" || rescan) {
        // Check both values of the second argument in the isolated host.
        // Its name and intended semantics aren't part of a public SDK.
        for (int i = 2; i <= 3; ++i) {
            apps.discoverApps("/tmp", rescan);
            std::fprintf(stderr, "after stock scan flag=%d attempt=%d count=%d AllPlay=%d stock=%d\n",
                         rescan, i, apps.getAppCount(), !!apps.getApp(name), !!apps.getApp("Image Viewer"));
            require(apps.getApp("Image Viewer") && bool(apps.getApp(name)) == rescan &&
                    apps.getAppCount() == (rescan ? 8 : 7), "unexpected incremental discovery");
        }
    }
    require(bool(apps.getApp(name)) == bool(source), "missing test source or unintended discovery");
    if (!source) return;

    // Queue a batch before the controller selects PropertyChangeMask. No
    // notifier can announce it. The first poll must consume both in order.
    Display *display = X11Utils::display();
    require(display, "fixture X11 display");
    const Atom requests = XInternAtom(display, ALLPLAY_REQUEST_ATOM, False);
    const unsigned long early[] = {ALLPLAY_EXPAND, ALLPLAY_SHRINK};
    XChangeProperty(display, DefaultRootWindow(display), requests, XA_CARDINAL, 32,
                    PropModeReplace, reinterpret_cast<const unsigned char *>(early), 2);
    XSync(display, False);

    auto *window = apps.getAppWindow(name, true);
    require(window, "AppWindow");
    auto *content = child<ExternalInteractiveView>(window, "ExternalInteractiveView");
    require(content, "plugin did not supply ExternalInteractiveView");
    AppViewManagerCoriander views;
    theAppViewManager = &views;
    UIMarkupLibrary::instance()->loadToLibrary("../assets/uiml/home.uiml", nullptr);
    center.addAppView(window, nullptr);
    auto *view = views.appByName(name);
    require(view && views.getAppWindow(name) == window, "app view identity");
    window->layout();
    window->placeRecursively();
    const QRect rect = content->relativePositionRect(window);
    std::fprintf(stderr, "registered=1 window=%dx%d content=%dx%d+%d+%d\n",
        window->size().width(), window->size().height(), rect.width(), rect.height(), rect.x(), rect.y());
    require(window->size() == QSize(1180,1020) && rect == QRect(0,0,1180,1020)
            && window->contentRect() == rect, "native content geometry");

    require(content->windowMatches(source, display) &&
            !content->windowMatches(DefaultRootWindow(display), display) &&
            content->findX11Window(0) == source, "AllPlayView source identity");
    content->setExternalWindowHandle(source);
    std::fprintf(stderr, "bound AllPlayView xid=%lu\n", source);

    const QString icon = (direct || rescan) ? "/tmp/AllPlayView/allplay.png" :
                                  "/tmp/qtcar-host/UI/apps/AllPlayView/allplay.png";
    require(!QImage(icon).isNull(), "PNG icon");
    auto info = AppLauncherInfo::makeApp(view, CenterDisplay::Standard);
    require(!info.isNull(), "AppLauncherInfo");
    info->setIconFilepath(icon);
    center.loadAppLauncher();
    auto *launcher = child<AppLauncher>(&center, "AppLauncher");
    require(launcher && launcher->getLauncherInfo(name).isNull(), "unexpected initial launcher state");
    // Start with a registered, unpinned entry in every live-window case.
    launcher->addLauncher(info, true);
    require(!launcher->getLauncherInfo(name).isNull(), "launcher lookup");
    launcher->setLauncherAvailable(name);
    launcher->updateVisibleIcons();
    std::fprintf(stderr, "launcher lookup=1 isShowingAppInBars=%d\n", launcher->isShowingAppInBars(name));

    // This fixture loads the plugin before it creates the app manager. Run
    // the Qt loop long enough to check delayed binding against the real ABI.
    Atom layout = XInternAtom(display, ALLPLAY_LAYOUT_ATOM, False);
    bool bound = false;
    for (int i = 0; i < 40 && !bound; ++i) {
        usleep(10000);
        QCoreApplication::processEvents();
        Atom type;
        int format;
        unsigned long count, extra;
        unsigned char *data = nullptr;
        if (XGetWindowProperty(display, DefaultRootWindow(display), layout, 0, 3,
                False, XA_CARDINAL, &type, &format, &count, &extra, &data) == Success &&
            data && type == XA_CARDINAL && format == 32 && count == 3 && !extra) {
            const auto *v = reinterpret_cast<unsigned long *>(data);
            bound = v[0] == 1180 && v[1] == 1020 &&
                    v[2] == (ALLPLAY_CONTROLS | ALLPLAY_MULTITOUCH);
        }
        if (data) XFree(data);
    }
    require(bound, "native touch and layout bound, parked fullscreen unavailable to empty host");
    if (!direct) checkCollisionChime();
    std::fprintf(stderr, "AllPlay layout controller bound, full 1180x1020 confirmed\n");

    // The isolated host has no occupancy or keyboard model. Place the
    // plugin's view on the center display for real QtCar hit testing.
    require(theTouchDevice, "center display touch device");
    theTouchDevice->setConsiderDisplayState(false);
    const QPoint origin(740, 80);
    auto *root = reinterpret_cast<DisplayView *>(&center);
    auto *popups = root->getSubViewByUIMarkupName("popups", false);
    auto *vital = root->getSubViewByUIMarkupName("vitalPopups", false);
    auto *overlays = root->getSubViewByUIMarkupName("overlays", false);
    require(popups && vital && overlays, "native layers");
    {
        // The empty model lacks the vehicle, climate and driver services.
        // Use named native views in their QtCar layers for hit testing.
        Opaque c, h, m, b;
        auto *cluster = new(&c) DisplayView(popups, nullptr);
        checkCollisionNotification(cluster);
        auto *hvac = new(&h) DisplayView(popups, nullptr);
        auto *menu = new(&m) DisplayView(popups, nullptr);
        auto *camera = new(&b) DisplayView(vital, nullptr);
        cluster->setViewName("ClusterWindow");
        hvac->setViewName("M3HVACPopup");
        menu->setViewName("ProfileDropDownMenu");
        cluster->setFrame(QRect(0,0,740,1100));
        hvac->setFrame(QRect(0,600,1920,500));
        menu->setFrame(QRect(680,50,400,550));
        camera->setFrame(QRect(20,215,700,360));
        camera->show(false);
        const QRect fullscreen(0,60,1920,1040);
        require(!allplay::placeBelowBlindSpot(root, content), "refuse unrelated parents");
        content->changeParent(root);
        content->setFrame(fullscreen);
        require(allplay::placeBelowBlindSpot(root, content) &&
                allplay::placeBelowBlindSpot(root, content), "popup stacking and repeat check");
        content->placeRecursively();
        require(content->parentView() == popups && cluster->getNextSibling() == content &&
                hvac->isInFrontOf(content) && menu->isInFrontOf(content) &&
                vital->isInFrontOf(popups) && overlays->isInFrontOf(vital) &&
                content->relativePositionRect(root) == fullscreen, "native control order and geometry");
        auto *device = reinterpret_cast<DisplayDevice *>(root);
        require(device->viewAtPoint({360,300}) == content &&
                device->viewAtPoint({870,220}) == menu &&
                device->viewAtPoint({1800,960}) == hvac, "driver menu and climate hit priority");
        menu->show(false);
        hvac->show(false);
        camera->show(true);
        require(device->viewAtPoint({360,300}) == camera &&
                device->viewAtPoint({870,220}) == content &&
                device->viewAtPoint({1800,960}) == content, "camera and dismissed panel hits");
        camera->setFrame(QRect(760,60,700,360));
        require(allplay::placeBelowBlindSpot(root, content) &&
                device->viewAtPoint({360,300}) == content &&
                device->viewAtPoint({870,220}) == camera &&
                content->relativePositionRect(root) == fullscreen, "moved camera above fullscreen");
        // Use plain views for the floating strip and its touch target. No
        // gear controls are instantiated and no input is injected into them.
        Opaque p, s;
        auto *panel = new(&p) DisplayView(vital, nullptr);
        auto *slider = new(&s) DisplayView(panel, nullptr);
        panel->setViewName("PRNDSidePanel");
        slider->setViewName("PRNDSlider");
        const QRect strip(0,50,102,502);
        const QRect closed = strip.translated(-strip.width(), 0);
        slider->setFrame(QRect(QPoint(), strip.size()));
        auto checkStrip = [&](const QRect &frame, DisplayView *leftHit) {
            panel->setFrame(frame);
            panel->placeRecursively();
            require(allplay::placeBelowBlindSpot(root, content) &&
                    content->relativePositionRect(root) == fullscreen &&
                    device->viewAtPoint({51,300}) == leftHit &&
                    device->viewAtPoint({120,300}) == content &&
                    device->viewAtPoint({870,220}) == camera,
                    "floating gear strip hit priority and unchanged fullscreen");
        };
        checkStrip(closed, content);
        panel->raise(nullptr);
        checkStrip(strip, slider);
        checkStrip(closed, content);
        slider->~DisplayView();
        panel->~DisplayView();
        std::fputs("PASS floating PRND: slider takes and returns left touches, AllPlay stays 1920x1040 at 0,60\n", stderr);
        camera->~DisplayView();
        menu->~DisplayView();
        hvac->~DisplayView();
        cluster->~DisplayView();
        std::fputs("PASS native layers: cluster < AllPlay 1920x1040 < climate and driver menu < camera\n", stderr);
    }
    content->setFrame(QRect(origin, rect.size()));
    content->setCanClearKeyFocus(false, false);
    content->placeRecursively();
    auto touch = [&](int id, TouchState state, QPoint point) {
        theTouchDevice->doTouchEvent(id, state, point + origin);
        require(theTouchDevice->getView(id) == (state == TouchUp ? nullptr : content),
                "QtCar contact routing");
        XSync(display, False);
        usleep(55000);
        QCoreApplication::processEvents();
    };

    // The first tap is above the video. The phone should see five pairs.
    const QPoint points[] = {{648,180}, {264,294}, {1032,294}, {648,510}, {264,726}, {1032,726}};
    for (const auto &point : points) {
        touch(2, TouchDown, point);
        touch(2, TouchUp, point);
    }
    // QtCar IDs need not match the HID slots. Spread two contacts, then
    // keep moving the second finger after lifting the first.
    touch(2, TouchDown, {392,510});
    touch(7, TouchDown, {904,510});
    touch(2, TouchMove, {264,438});
    touch(7, TouchMove, {1032,582});
    touch(2, TouchUp,   {264,438});
    touch(7, TouchMove, {1032,654});
    touch(7, TouchUp,   {1032,654});
    std::fputs("native view sent six taps and a two-finger gesture through TouchDevice\n", stderr);
    if (direct) {
        checkScheduler(root, display, source);
        // Return the touch fixture to its window. Let the plugin handle every
        // resize in the FCW sequence while the native chime is playing.
        Opaque storage;
        auto *cluster = new(&storage) DisplayView(popups, nullptr);
        cluster->setViewName("ClusterWindow");
        cluster->setFrame(QRect(0, 0, 740, 1100));
        content->changeParent(window);
        content->setFrame(rect);
        foreground = view;
        const Atom restore = XInternAtom(display, ALLPLAY_RESTORE_ATOM, False);
        const unsigned long settings[] = {0, 1};
        const unsigned long expand = ALLPLAY_EXPAND;
        XChangeProperty(display, DefaultRootWindow(display), restore, XA_CARDINAL, 32,
                        PropModeReplace, reinterpret_cast<const unsigned char *>(settings), 2);
        XChangeProperty(display, DefaultRootWindow(display), requests, XA_CARDINAL, 32,
                        PropModeReplace, reinterpret_cast<const unsigned char *>(&expand), 1);
        XSync(display, False);
        checkCollisionChime(content);
        checkWheelWarning(content);
        checkVisualCollision(content);
        checkFixedSize(content);
        foreground = nullptr;
        XDeleteProperty(display, DefaultRootWindow(display), restore);
        cluster->~DisplayView();
    }

    // Finish input before waiting for the real timer. Remove only the icon
    // in one case, keeping the launcher, view and process alive.
    const bool missingEntry = scenario == "registered";
    if (missingEntry || rescan) {
        if (missingEntry) {
            launcher->removeLauncherByName(name);
            require(launcher->getLauncherInfo(name).isNull(), "launcher entry removal");
        }
        const int initialIcons = BreadcrumbManager::instance()->icons;
        QElapsedTimer elapsed;
        elapsed.start();
        while (missingEntry && launcher->getLauncherInfo(name).isNull() && elapsed.elapsed() < 6000) {
            usleep(20000);
            QCoreApplication::processEvents();
        }
        const auto entry = launcher->getLauncherInfo(name);
        require(!entry.isNull(), "launcher entry not restored");
        require((entry.data() != info.data()) == missingEntry, "unexpected launcher entry identity");
        elapsed.restart();
        while (elapsed.elapsed() < 5300) {
            usleep(20000);
            QCoreApplication::processEvents();
        }
        require(launcher->getLauncherInfo(name).data() == entry.data() &&
                views.appByName(name) == view && views.getAppWindow(name) == window,
                "launcher check replaced the entry, view or window");
        require(BreadcrumbManager::instance()->icons == initialIcons + int(missingEntry),
                "unexpected number of launcher icons");
        std::fprintf(stderr, "PASS launcher %s, stable entry and view\n",
                     missingEntry ? "restored" : "unchanged");
    }
}

int main(int argc, char **argv) {
    if (argc != 3 || getuid() == 0 || access("/.dockerenv", F_OK) ||
        !std::getenv("DISPLAY") || std::strcmp(std::getenv("DISPLAY"), ":98") ||
        chdir("/tmp/qtcar-host/UI/bin")) return 2;
    char *end = nullptr;
    Window source = std::strtoul(argv[1], &end, 10);
    if (*end || end == argv[1]) return 2;
    const QString scenario = QString::fromAscii(argv[2]);
    QApplication app(argc, argv);
    {
        EmptyModel model;
        exercise(source, scenario);
    }
    DataValueManager::instance()->prefinalize();
    DataValueManager::instance()->finalize();
    TThreadManager::instance()->finalize();
    return 0;
}
