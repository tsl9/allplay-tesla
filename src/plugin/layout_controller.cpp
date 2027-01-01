// Native QtCar owns every window, popup, and foreground decision.
#include "qtcar_window.h"
#include "qtcar_inputs.h"
#include "vehicle_link.h"
#include "layout_policy.h"
#include "expand_trace.h"
#include "driver_alerts.h"
#include "qtcar_fcw.h"
#include "staged_update.h"
#include "geofence_filter.h"
#include "qtcar_wifi_resume.h"
#include "update_prompt.h"
#include <QtCore/QBasicTimer>
#include <QtCore/QCoreApplication>
#include <QtCore/QElapsedTimer>
#include <QtCore/QEvent>
#include <QtCore/QMetaType>
#include <QtCore/QPointer>
#include <QtCore/QSharedPointer>
#include <QtCore/QSocketNotifier>
#include <QtCore/QVariant>
// Include before Xlib defines Bool, which would shadow QVariant::Bool.
#include "qtcar_optional.h"
#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include "layout_preferences.h"
#include "qtcar_touch.h"
#include <cstdio>
#include <cstring>
#include <dlfcn.h>

class VizClient : public QObject {
public:
    static VizClient *instance();
    const unsigned char *data() const;
};
class Alert;
class AlertList : public QObject {
public:
    static AlertList *instance();
    Alert *findAlertByName(const QString &);
};
class AppLauncherInfo;
class CenterDisplay : public DisplayView {
public:
    enum DismissBehavior : int { Standard = 7 };
    void addLauncherToBars(QSharedPointer<AppLauncherInfo>);
    void maximizeAppWindow(const QString &, bool);
    bool isControlsPanelOpen();
};
class AppView;
class AppViewManagerCoriander {
public:
    AppWindow *getAppWindow(const QString &);
    AppView *appByName(const QString &);
    AppView *activeApp();
    bool currentAppExpanded();
    void dismissApp(const QString &);
    void selectApp(const QString &);
};
class AppLauncherInfo {
public:
    static QSharedPointer<AppLauncherInfo> makeApp(AppView *, CenterDisplay::DismissBehavior);
    void setIconFilepath(const QString &);
};
class AppLauncher {
public:
    bool isOpen() const;
    QSharedPointer<const AppLauncherInfo> getLauncherInfo(const QString &);
    void setLauncherAvailable(const QString &);
    void updateVisibleIcons();
};
class PopupView {
public:
    bool isPopupActive();
};
class PRNDSidePanel : public DisplayView {
public:
    static PRNDSidePanel *getPRNDSlidePanel();
};
class PrimaryCardContainer : public DisplayView {
public:
    bool voiceCardsVisible();
};
extern CenterDisplay *theCenterDisplay;
extern DisplayView *theStatusBar;
extern AppViewManagerCoriander *theAppViewManager;

// Same read-only display value used by the QEMU adapter. No gear requests.
class ShiftStateDataValueDataHolder;
template<class T> class TypedDataValue {
public:
    QVariant variant() const;
};
// The host object is a QObject-derived ShiftStateDataValue. Declaring the
// global as the empty method-only ABI view can fold its identity check away.
class ShiftStateDataValue;
extern ShiftStateDataValue VAPI_shiftState;
namespace VehicleUtils {
    bool isGearValid();
    bool isGearReverse();
}

namespace {
using namespace allplay;
constexpr char blindSpotShowing[] = "GUI_blindspotCameraShowing";
constexpr char parkAssistActive[] = "GUI_parkAssistActive";

const char *providerName(const void *symbol) {
    Dl_info info{};
    if (!dladdr(symbol, &info) || !info.dli_fname) return "unknown";
    const char *slash = std::strrchr(info.dli_fname, '/');
    return slash ? slash + 1 : info.dli_fname;
}

int integerValue(const char *key) {
    const auto value = readQtCarValue(key);
    if (value.userType() == qMetaTypeId<bool>()) return int(value.toBool());
    return value.userType() == qMetaTypeId<int>() ? value.toInt() : -1;
}

int booleanFlag(const char *key) {
    const QVariant value = readQtCarValue(key);
    return value.userType() == qMetaTypeId<bool>() ? int(value.toBool()) : -1;
}

Gear currentGear(GearReadInfo &info) {
    // Keep the host checks short-circuited. Diagnostics must not query a
    // second source when the host has already decided the result.
    if (!VehicleUtils::isGearValid()) {
        info = {GearPath::ValidityRejected};
        return Gear::Unknown;
    }
    if (VehicleUtils::isGearReverse()) {
        info = {GearPath::ReverseHelper};
        return Gear::Reverse;
    }
    // Use the same method-only view as qtcar_values.cpp at the call site.
    using ShiftView = TypedDataValue<ShiftStateDataValueDataHolder>;
    const QVariant shift = reinterpret_cast<const ShiftView *>(&VAPI_shiftState)->variant();
    info = {GearPath::Mapped, shift.userType(), shift.isNull()};
    bool ok = false;
    const int value = shift.toInt(&ok);
    if (!ok) {
        info.path = shift.isValid() ? GearPath::ConversionFailed : GearPath::InvalidVariant;
        return Gear::Unknown;
    }
    switch (value) {
    case 1: return Gear::Park;
    case 2: return Gear::Reverse;
    case 3: return Gear::Neutral;
    case 4: return Gear::Drive;
    default:
        info.path = GearPath::UnmappedCode;
        return Gear::Unknown;
    }
}

class LayoutController final : public QObject {
    const QString name = QString::fromAscii("AllPlay");
    QPointer<QObject> window, center, launcher;
    QPointer<QObject> contentObject;
    DisplayView *contentView = nullptr;
    QPointer<QObject> camera;
    QList<QPointer<QObject>> blockers;
    UpdatePromptSuppression updateSuppression;
    StagedUpdateFilter stagedUpdate;
    GeofenceFilter geofence;
    WifiResumeFilter wifiResume;
    QPointer<QObject> updatePrompt, hiddenPrompt, updateButton;
    bool updateButtonHidden = false;
    bool inspectPopups = false;
    qint64 nextUpdateCheck = 0;
    bool watchingCamera = false, cameraVisible = false;
    long long cameraLastActive = 0;
    // Native maximize hides the status row in Park. Both gears use only
    // the space between the host's status bar and bottom dock.
    bool presented = false, recheckLayers = false;
    QPointer<QObject> cluster, cards, cardLayer, cardBelow, cardAbove;
    QPointer<QObject> clusterNotifications;
    QPointer<VizClient> viz;
    QPointer<AlertList> alerts;
    const QString collisionEvent = QString::fromLatin1("APP_w260_collisionWarningEvent");
    unsigned lastCollisionSources = 0;
    qint64 nextNotificationCheck = 0;
    driver_alerts::Mask pendingWarnings = 0;
    QRect cardFrame;
    QSize restoreSize;
    LayoutPolicy policy;
    ExpandTrace expandTrace{QMetaType::typeName};
    const VehicleLink &inputs;
    GearStripTimeout gearStrip;
    QtCarTouch touch;
    bool hadForeground = false, coveredExpand = false;
    QElapsedTimer clock;
    static constexpr int launcherCheckMs = 5000;
    qint64 nextLauncherCheck = launcherCheckMs;
    QBasicTimer refresh;
    int layoutTimerId = 0;
    QSocketNotifier *requestNotifier = nullptr;
    bool requestPending = false, preferencesChanged = false;
    bool applying = false, refreshAfterApply = false;
    Display *d = nullptr;
    Atom request, layout, lastLayout, restoreSettings, fixedSizeSetting;
    Atom otaSwitch, otaStatus, geofenceSwitch, viewerSelection;
    unsigned long lastOtaStatus[5] = {~0UL};
    QSize publishedSize;
    unsigned publishedFlags = 0;
    unsigned assistReturn = 0;
    long long lastLayerChange = -1;

    AppWindow *appWindow() const { return reinterpret_cast<AppWindow *>(window.data()); }
    DisplayView *content() const { return contentObject ? contentView : nullptr; }
    QSize contentSize() const {
        if (presented && content()) {
            const QSize size = content()->size();
            if (size.width() > 0 && size.height() > 0) return size;
        }
        return appWindow()->contentRect().size();
    }

    void readPreferences() {
        preferencesChanged = false;
        const auto settings = allplay_read_restore(d, restoreSettings);
        const bool fixed = allplay_read_fixed_size(d, fixedSizeSetting);
        policy.configureRestore(settings.enabled, settings.seconds, fixed);
        if (fixed) pendingWarnings = 0;
    }

    // The X server outlives a QtCar restart. Keep the last width separate
    // from the transient viewer layout and the viewer's preferences.
    void saveLayout() {
        const unsigned long value = unsigned(policy.savedLayout());
        XChangeProperty(d, DefaultRootWindow(d), lastLayout, XA_CARDINAL, 32, PropModeReplace,
                        reinterpret_cast<const unsigned char *>(&value), 1);
        XFlush(d);
    }

    QObject *findLauncher() const {
        QObject *found = nullptr;
        for (auto *child : center->children()) {
            if (!child->inherits("AppLauncher")) continue;
            // Wait for the old launcher to go away during a panel replacement.
            if (found) return nullptr;
            found = child;
        }
        return found;
    }

    void checkLauncher() {
        const auto now = clock.elapsed();
        if (now < nextLauncherCheck) return;
        nextLauncherCheck = now + launcherCheckMs;
        if (center.data() != reinterpret_cast<QObject *>(theCenterDisplay)) return;
        launcher = findLauncher();
        if (!launcher) return;
        auto *bar = reinterpret_cast<AppLauncher *>(launcher.data());
        // An unpinned or temporarily hidden app still has a launcher entry.
        // Respect the host's visibility policy and the driver's favorites.
        if (!bar->getLauncherInfo(name).isNull() || integerValue(qtcar_display::ready) != 1 ||
            readQtCarValue("GUI_barAppsCustomizing").toBool()) return;
        auto *view = theAppViewManager->appByName(name);
        if (!view || theAppViewManager->getAppWindow(name) != appWindow()) return;

        // Reuse only the current window. Never create a second view or run
        // discovery here. Host callbacks can destroy this controller.
        QPointer<QObject> guard(this);
        const auto stillCurrent = [&] {
            return guard && window && center && launcher &&
                center.data() == reinterpret_cast<QObject *>(theCenterDisplay) &&
                theAppViewManager && theAppViewManager->appByName(name) == view &&
                theAppViewManager->getAppWindow(name) == appWindow();
        };
        auto info = AppLauncherInfo::makeApp(view, CenterDisplay::Standard);
        if (info.isNull() || !stillCurrent()) return;
#ifndef ALLPLAY_QTCAR_2026_2_11
        info->setIconFilepath(QString::fromLatin1("/usr/tesla/UI/apps/AllPlayView/allplay.png"));
#endif
        if (!stillCurrent() || !bar->getLauncherInfo(name).isNull()) return;
        theCenterDisplay->addLauncherToBars(info);
        if (!stillCurrent()) return;
        const auto entry = bar->getLauncherInfo(name);
        if (entry.isNull()) {
            nextLauncherCheck = now + 30000;
            std::fputs("AllPlay: launcher entry still missing, retry in 30s\n", stderr);
            return;
        }
        // A newly created entry starts unavailable. Only enable our own
        // addition, never an existing entry or a replacement made by QtCar.
        if (entry.data() != info.data()) return;
        bar->setLauncherAvailable(name);
        if (!stillCurrent() || bar->getLauncherInfo(name).data() != info.data()) return;
        bar->updateVisibleIcons();
        std::fputs("AllPlay: restored missing launcher entry\n", stderr);
    }

    static bool hasUpdateIcon(QObject *button, QObject *source) {
        if (!button || !button->inherits("ButtonView") || !source) return false;
        for (auto *child : button->children()) {
            if (!child->inherits("StatusIcon")) continue;
            auto *icon = reinterpret_cast<DisplayView *>(child);
            if (icon->parentView() == reinterpret_cast<DisplayView *>(button) &&
                icon->valueSource() == reinterpret_cast<DataValue *>(source))
                return true;
        }
        return false;
    }

    QObject *findUpdateButton() {
        // Search the live status bar first. The controls drawer has a
        // separate update entry which must stay usable.
        auto *bar = theStatusBar ? theStatusBar : theCenterDisplay;
        auto *near = bar->getSubViewByUIMarkupName(QString::fromLatin1("StatusBarNearLayout"), true);
        auto *parent = near ? near : bar;
        auto *view = parent->getSubViewByUIMarkupName(
            QString::fromLatin1("ScheduleStatusBarItem"), true);
        auto *button = reinterpret_cast<QObject *>(view);
        if (near && button && button->inherits("ButtonView") && view->parentView() == near)
            return button;
        auto *source = findQtCarValue(update_prompt::statusIcon);
        if (hasUpdateIcon(button, source)) return button;
        // The status item can be added before QtCar assigns its view name.
        if (near)
            for (auto *child : reinterpret_cast<QObject *>(near)->children())
                if (hasUpdateIcon(child, source)) return child;
        return nullptr;
    }

    void syncUpdateButton(int icon, bool hide) {
        if (updateButton && theStatusBar && !nativeView(updateButton)->isChildOf(theStatusBar)) {
            QObject::disconnect(updateButton, nullptr, this, nullptr);
            updateButton = nullptr;
        }
        if (!updateButton) {
            updateButtonHidden = false;
            if (!hide) return;
            updateButton = findUpdateButton();
            if (!updateButton) return;
            observe(updateButton, "visibleFlagChanged(DisplayView*)", 9);
        }
        auto *button = nativeView(updateButton);
        if (hide) {
            // Check the local visibility bit even while the bar is offscreen.
            if (!button->isVisible(button)) return;
            updateButtonHidden = true;
            button->show(false);
        } else if (updateButtonHidden) {
            updateButtonHidden = false;
            // Mirror the host's current visibility rule, not the old icon.
            if (icon <= 0) return;
#ifdef ALLPLAY_QTCAR_2026_2_11
            if (qtcar_optional::readBool(center.data(), "isControlsPanelOpen()",
                                         "controlsPanelOpen").value_or(false)) return;
            if (!updateButton || nativeView(updateButton) != button) return;
#else
            if (theCenterDisplay->isControlsPanelOpen()) return;
#endif
            if (!button->isVisible(button)) button->show(true);
        }
    }

    bool viewerBlocksUpdates() const {
        unsigned long report[3];
        return allplay_read_cardinals(d, otaSwitch, report, 3) && report[1] == 1 &&
               update_prompt::freshViewer(report, XGetSelectionOwner(d, viewerSelection),
                                          allplay_boot_seconds());
    }

    bool geofenceEnabled() const {
        unsigned long enabled = 0;
        return allplay_read_cardinals(d, geofenceSwitch, &enabled, 1) && enabled == 1;
    }

    int updateSource() const {
#ifdef ALLPLAY_QTCAR_2026_2_11
        // Only the viewer owns the settings snapshot on this host.
        return viewerBlocksUpdates() ? ALLPLAY_OTA_VIEWER : ALLPLAY_OTA_UNKNOWN;
#else
        return update_prompt::switchSource([this] { return viewerBlocksUpdates(); });
#endif
    }

    static bool isScheduler(QObject *popup) {
        if (!popup || !update_prompt::matches(popup->metaObject()->className())) return false;
        auto *view = reinterpret_cast<DisplayView *>(popup);
        return view->getSubViewByUIMarkupName(QString::fromLatin1("InstallNowButton"), true) &&
               view->getSubViewByUIMarkupName(QString::fromLatin1("ScheduleButton"), true) &&
               popup->metaObject()->indexOfSlot("dismiss()") >= 0;
    }

    void watchUpdatePrompt(QObject *popup) {
        const auto *type = popup->metaObject()->className();
        if (std::strcmp(type, "PopupView") && !update_prompt::matches(type)) return;
        const auto direct = Qt::ConnectionType(Qt::DirectConnection | Qt::UniqueConnection);
        observe(popup, "viewNameChanged(DisplayView*,QString)", 10, direct);
        observe(popup, "visibleFlagChanged(DisplayView*)", 10, direct);
        // A reused popup might already have its final name and children.
        if (update_prompt::matches(type)) hideSchedulerBeforePaint(popup);
    }

    // popupWillShow runs in the base constructor. UIML assigns the instance
    // name after creating both buttons, before layout and the first paint.
    void hideSchedulerBeforePaint(QObject *popup) {
        if (!d || !window || !center || center.data() != reinterpret_cast<QObject *>(theCenterDisplay) ||
            !isScheduler(popup) || (hiddenPrompt && hiddenPrompt != popup)) return;
        auto *view = reinterpret_cast<DisplayView *>(popup);
        if (!view->isVisible(view) || !reinterpret_cast<PopupView *>(popup)->isPopupActive() ||
            !update_prompt::suppression(updateSource(), -1, booleanFlag(update_prompt::mandatory),
                                        booleanFlag).prompt) return;
        updatePrompt = popup;
        if (hiddenPrompt != popup) {
            hiddenPrompt = popup;
            // QtCar registers its dismissal callback after template creation.
            // Unwind the modal stack on the next turn, ahead of normal redraws.
            QCoreApplication::postEvent(this, new QEvent(QEvent::User), Qt::HighEventPriority);
        }
        view->show(false);
    }

    void restoreHiddenPrompt() {
        auto *popup = hiddenPrompt.data();
        hiddenPrompt = nullptr;
        if (popup && reinterpret_cast<PopupView *>(popup)->isPopupActive())
            reinterpret_cast<DisplayView *>(popup)->show(true);
    }

    void customEvent(QEvent *event) override {
        if (event->type() == QEvent::User && hiddenPrompt && window && !applying &&
            !QCoreApplication::closingDown()) {
            nextUpdateCheck = 0;
            checkUpdatePrompt();
        }
    }

    void reportUpdateStatus(int source, int icon, int required, update_prompt::Suppression suppress) {
        unsigned long button = ALLPLAY_OTA_NATIVE;
        if (suppress.status) {
            auto *view = nativeView(updateButton);
            button = !view ? ALLPLAY_OTA_MISSING :
                     view->isVisible(view) ? ALLPLAY_OTA_VISIBLE : ALLPLAY_OTA_HIDDEN;
        }
        unsigned long report[] = {unsigned(source), unsigned(icon), unsigned(required),
                                  button, suppress.prompt};
        if (!std::memcmp(report, lastOtaStatus, sizeof report)) return;
        std::memcpy(lastOtaStatus, report, sizeof report);
        XChangeProperty(d, DefaultRootWindow(d), otaStatus, XA_CARDINAL, 32, PropModeReplace,
                        reinterpret_cast<unsigned char *>(report), 5);
        XFlush(d);
    }

    void checkUpdatePrompt() {
        const auto now = clock.elapsed();
        if (now < nextUpdateCheck || !center ||
            center.data() != reinterpret_cast<QObject *>(theCenterDisplay)) return;
        nextUpdateCheck = now + 250;
        // Fallback for hosts without a name signal or with late-created buttons.
        if (inspectPopups && !hiddenPrompt) {
            inspectPopups = false;
            for (const auto &entry : blockers)
                if (entry && update_prompt::matches(entry->metaObject()->className()))
                    updatePrompt = entry;
        }
        const int source = updateSource();
        int icon = integerValue(update_prompt::statusIcon);
        // Match ScheduleStatusBarItem::getIcon when the host has not yet
        // published its derived index. An explicit no-icon (0) wins.
        if (icon < 0 && booleanFlag(update_prompt::available) == 1) {
            const int scheduled = booleanFlag(update_prompt::scheduled);
            if (scheduled >= 0) icon = 1 + scheduled;
        }
        const int required = booleanFlag(update_prompt::mandatory);
        const auto suppress = update_prompt::suppression(source, icon, required, booleanFlag);
        QPointer<QObject> guard(this);
        // Some hosts report all appointments through Scheduled alone.
        const bool separateAutoSchedule = suppress.prompt && findQtCarValue(update_prompt::autoScheduled);
        // A rescan can reset the reminder flag. Apply its policy afterwards.
        stagedUpdate.sync(update_prompt::filterStaged(suppress, booleanFlag, separateAutoSchedule));
        if (!guard || !center || center.data() != reinterpret_cast<QObject *>(theCenterDisplay)) return;
        geofence.sync(geofenceEnabled());
        // QtCar checks this flag before creating the automatic reminder.
        updateSuppression.sync(suppress.prompt);
        if (!guard || !center || center.data() != reinterpret_cast<QObject *>(theCenterDisplay)) return;
        syncUpdateButton(icon, suppress.status);
        if (!guard || !center) return;
        reportUpdateStatus(source, icon, required, suppress);
        if (!updatePrompt) return;

        // A scheduler can already be open or be requested directly.
        auto *popup = updatePrompt.data();
        auto *view = nativeView(updatePrompt);
        if (!view->parentView() || !reinterpret_cast<PopupView *>(popup)->isPopupActive()) {
            hiddenPrompt = nullptr;
            return;
        }
        if (!blockers.contains(popup)) blockers.append(popup);
        if (!suppress.prompt || !isScheduler(popup)) {
            restoreHiddenPrompt();
            return;
        }
        updatePrompt = nullptr;
        const bool invoked = QMetaObject::invokeMethod(popup, "dismiss", Qt::DirectConnection);
        if (!guard) return;
        // A slot can decline dismissal. Never leave an invisible modal dialog.
        if (hiddenPrompt == popup && reinterpret_cast<PopupView *>(popup)->isPopupActive()) {
            QObject::disconnect(popup, nullptr, this, nullptr);
            restoreHiddenPrompt();
            return;
        }
        if (hiddenPrompt == popup) hiddenPrompt = nullptr;
        if (invoked) std::fputs("AllPlay: dismissed software update scheduler\n", stderr);
    }

    bool bind() {
        // LoadPlugin precedes addAppView. Wait for the registered instance,
        // without attempting to discover or register the app again.
        if (!theCenterDisplay || !theAppViewManager) return false;
        auto *view = reinterpret_cast<QObject *>(theAppViewManager->appByName(name));
        if (!view || theAppViewManager->getAppWindow(name) != appWindow()) return false;
        center = reinterpret_cast<QObject *>(theCenterDisplay);
        launcher = findLauncher();
        if (!observe(center, "popupWillShow(PopupView*)", 0) || !(d = XOpenDisplay(nullptr))) {
            std::fputs("AllPlay: native layout unavailable\n", stderr);
            deleteLater();
            return false;
        }
        // An update may already be on screen when AllPlayView loads.
        for (const char *id : {"SoftwareUpdateScheduler", "SoftwareUpdateSchedulerPopup"}) {
            auto *existing = reinterpret_cast<QObject *>(theCenterDisplay->getSubViewByUIMarkupName(
                QString::fromLatin1(id), true));
            if (existing && update_prompt::matches(existing->metaObject()->className())) {
                updatePrompt = existing;
                break;
            }
        }
        for (const char *key : {UpdatePromptSuppression::key, update_prompt::scheduled,
                                update_prompt::mandatory, update_prompt::available,
                                update_prompt::autoScheduled, update_prompt::installing,
                                update_prompt::gatewayInstalling,
                                update_prompt::mapUpdate, update_prompt::gameUpdate}) {
            auto *value = findQtCarValue(key);
            if (value && value->inherits("BoolDataValue"))
                observe(value, "boolValueChanged(BoolDataValue*)", 9, Qt::AutoConnection);
        }
        auto *icon = findQtCarValue(update_prompt::statusIcon);
        if (icon && icon->inherits("IntDataValue"))
            observe(icon, "intValueChanged(IntDataValue*)", 9, Qt::AutoConnection);
        request = XInternAtom(d, ALLPLAY_REQUEST_ATOM, False);
        layout = XInternAtom(d, ALLPLAY_LAYOUT_ATOM, False);
        otaSwitch = XInternAtom(d, ALLPLAY_OTA_ATOM, False);
        otaStatus = XInternAtom(d, ALLPLAY_OTA_STATUS_ATOM, False);
        geofenceSwitch = XInternAtom(d, ALLPLAY_GEOFENCE_ATOM, False);
        viewerSelection = XInternAtom(d, ALLPLAY_TOUCH_ATOM, False);
        lastLayout = XInternAtom(d, ALLPLAY_LAST_LAYOUT_ATOM, False);
        restoreSettings = XInternAtom(d, ALLPLAY_RESTORE_ATOM, False);
        fixedSizeSetting = XInternAtom(d, ALLPLAY_FIXED_SIZE_ATOM, False);
        XSelectInput(d, DefaultRootWindow(d), PropertyChangeMask);
        readPreferences();
        unsigned long saved;
        if (allplay_read_cardinals(d, lastLayout, &saved, 1) &&
            (saved == unsigned(Layout::Right) || saved == unsigned(Layout::Full)))
            policy.resumeLayout(Layout(saved));
        // The viewer can already have queued a request during registration.
        // Consume it in the first layout pass, using the normal policy gates.
        requestNotifier = new QSocketNotifier(ConnectionNumber(d), QSocketNotifier::Read, this);
        if (!observe(requestNotifier, "activated(int)", 6)) {
            delete requestNotifier;
            requestNotifier = nullptr;
            std::fputs("AllPlay: layout requests using timer fallback\n", stderr);
        }
        // Only listen to the same object used by currentGear(). The signal
        // schedules an ordinary layout pass, never supplies a gear or a grant.
        const char *origin = nullptr;
        auto *found = findQtCarValue("VAPI_shiftState", &origin);
        const auto shift = qtcar_optional::checkShiftSource(found, &VAPI_shiftState);
        const auto subscriptions = qtcar_optional::watchLayout(view, shift.object,
            [this](QObject *source, const char *signature) {
                return tryObserve(source, signature, 2, Qt::AutoConnection);
            });
        std::fprintf(stderr, "AllPlay: layout controller ready, window signals=%d "
                     "visibility=%s permissionSignal=%d shiftSignal=%s\n",
                     int(subscriptions.visibility != nullptr),
                     subscriptions.visibility ? subscriptions.visibility : "poll",
                     int(subscriptions.permission), subscriptions.shift ? subscriptions.shift : "poll");
        // One startup record, only object and connection metadata. Do not
        // sample a value or call the validity helper for this diagnostic.
        std::fprintf(stderr, "[AllPlayShift] shiftLookup=%s shiftAddress=%s shiftType=%s "
                     "shiftConnect=%s generic=%s typed=%s qtClass=%.64s "
                     "shiftProvider=%.64s validityProvider=%.64s\n",
                     origin, shift.address, shift.type,
                     qtcar_optional::signalStatus(subscriptions.shiftConnection()),
                     qtcar_optional::signalStatus(subscriptions.generic),
                     qtcar_optional::signalStatus(subscriptions.typed), shift.className,
                     providerName(&VAPI_shiftState),
                     providerName(reinterpret_cast<const void *>(&VehicleUtils::isGearValid)));
        // Both side cameras use BlindSpotOverlayView, outside the popup
        // stack. Observe actual visibility, including changes of side.
        auto *showing = findQtCarValue(blindSpotShowing);
        const bool watchingSide = showing && observe(showing, "boolValueChanged(BoolDataValue*)",
                                                     2, Qt::AutoConnection);
        std::fprintf(stderr, "AllPlay: blind spot visibility signal=%d\n", watchingSide);
        // CarParkView owns this flag. The feature enablement and chime
        // settings can remain on even when no distance warning is visible.
        auto *assist = findQtCarValue(parkAssistActive);
        const bool watchingAssist = assist && observe(assist, "boolValueChanged(BoolDataValue*)",
                                                       11, Qt::AutoConnection);
        std::fprintf(stderr, "AllPlay: park assist signal=%d\n", watchingAssist);
        // Both the GUI booleans and vehicle enums emit the base signal.
        // Coalesce on the Qt thread and keep the 100 ms poll as fallback.
        unsigned watched = 0;
        for (const char *key : driver_alerts::watched) {
            auto *value = findQtCarValue(key);
            if (value && observe(value, "valueChanged(DataValue*)", 11, Qt::AutoConnection))
                ++watched;
            else
                std::fprintf(stderr, "AllPlay: polling driver alert %s\n", key);
        }
        std::fprintf(stderr, "AllPlay: driver alert signals=%u\n", watched);
        // Read the scene before it is turned into a cluster notification.
        // The active alert list can also carry an FCW without a DAS sample.
        viz = VizClient::instance();
        alerts = AlertList::instance();
        if (viz && viz->thread() != thread()) viz = nullptr;
        if (alerts && alerts->thread() != thread()) alerts = nullptr;
        const bool visual = viz && observe(viz, "drivableSpaceFcwActiveChanged()", 11, Qt::AutoConnection);
        const bool added = alerts && observe(alerts, "alertListNewAlert(Alert*)", 11, Qt::AutoConnection);
        const bool cleared = alerts && observe(alerts, "alertListClearedAlert()", 11, Qt::AutoConnection);
        std::fprintf(stderr, "AllPlay: FCW signals visual=%d added=%d cleared=%d\n", visual, added, cleared);
        for (const char *key : qtcar_display::watched) {
            auto *value = findQtCarValue(key);
            if (!value || !observe(value, "valueChanged(DataValue*)", 2, Qt::AutoConnection))
                std::fprintf(stderr, "AllPlay: polling display state %s\n", key);
        }
        // The profile dropdown and climate sheet are native views, not
        // PopupView instances. Let QtCar keep their gestures and stacking.
        const bool menus = observe(center, "disclosureAreaChanged(QRect)", 7);
        auto *hvac = findQtCarValue("GUI_hvacPopupActive");
        const bool climate = hvac && hvac->inherits("BoolDataValue") &&
            observe(hvac, "boolValueChanged(BoolDataValue*)", 7, Qt::AutoConnection);
        std::fprintf(stderr, "AllPlay: native panels menu=%d climate=%d\n", menus, climate);
        if (contentObject && observe(contentObject, "touched(DisplayView*,QPoint)", 3) &&
            observe(contentObject, "dragged(DisplayView*,QSize)", 4) &&
            observe(contentObject, "released(DisplayView*)", 4) &&
            observe(contentObject, "touchCanceled(DisplayView*)", 5))
            touch.bind(d, content());
        std::fprintf(stderr, "AllPlay: native touch slots=%d\n", touch.enabled() ? 2 : 1);
        return true;
    }

    // Resolve each signal on the live Qt 4 object at bind time.
    qtcar_optional::SignalAttempt tryObserve(QObject *obj, const char *signal, int slot,
                                             Qt::ConnectionType connection) {
        using qtcar_optional::SignalAttempt;
        const int index = obj->metaObject()->indexOfSignal(signal);
        if (index < 0) return SignalAttempt::Missing;
        const bool connected = QMetaObject::connect(obj, index, this,
            QObject::staticMetaObject.methodCount() + slot, connection, nullptr);
        return connected ? SignalAttempt::Connected : SignalAttempt::Rejected;
    }

    bool observe(QObject *obj, const char *signal, int slot,
                 Qt::ConnectionType connection = Qt::DirectConnection) {
        return tryObserve(obj, signal, slot, connection) == qtcar_optional::SignalAttempt::Connected;
    }

    driver_alerts::Mask currentWarnings() {
        auto warnings = driver_alerts::active(integerValue);
        if (readQtCarValue(parkAssistActive).toBool()) warnings |= driver_alerts::ParkAssist;
        const bool das = warnings & driver_alerts::ForwardCollision;
        const bool visual = viz && visualCollisionActive(viz->data());
        const bool event = alerts && alerts->findAlertByName(collisionEvent);
        const bool notice = hasCollisionNotification(clusterNotifications);
        const unsigned sources = das | (visual << 1) | (event << 2) | (notice << 3);
        if (sources != lastCollisionSources) {
            lastCollisionSources = sources;
            std::fprintf(stderr, "[AllPlayFCW] das=%d visual=%d app_w260=%d notice=%d\n",
                         das, visual, event, notice);
        }
        return driver_alerts::withCollisionSources(warnings, visual, event, notice);
    }

    WindowState state() {
        WindowState s;
        auto *active = theAppViewManager->activeApp();
        s.active = active && active == theAppViewManager->appByName(name);
        s.settled = s.active && theAppViewManager->currentAppExpanded();
        s.otherApp = active && !s.active;
        s.screen = qtcar_display::state(integerValue);
        s.connected = inputs.session() && inputs.linked();
        s.covered = s.screen == ScreenState::Inactive || !blockers.isEmpty() ||
            (launcher && reinterpret_cast<AppLauncher *>(launcher.data())->isOpen());
        s.allowed = appWindow()->appIsAllowed();
        s.warnings = currentWarnings();
        // The center display decides whether to accept a native request.
        // Reflect only the width actually granted to the content view.
        s.wide = contentSize().width() > 1180;
        s.presented = presented;
        s.gear = currentGear(s.gearRead);
        // A remote-debug host can have no valid gear report. Treat unknown as
        // Park only for the active, allowed app, and only when no earlier
        // blocker (reversing, camera, overlay or permission) has fired.
        // Parking assist and driver alerts are still checked afterwards.
        if (s.gear == Gear::Unknown && s.active && s.allowed) {
            ExpandBlock firstBlock;
            policy.flags(s, &firstBlock);
            if (firstBlock == ExpandBlock::GearUnknown) {
                s.gear = Gear::Park;
                s.assumedPark = true;
            }
        }
        return s;
    }

    static DisplayView *nativeView(const QPointer<QObject> &object) {
        return reinterpret_cast<DisplayView *>(object.data());
    }

    static bool isVoiceCard(QObject *child) {
        return child->inherits("VoiceRecCard") || child->inherits("WakeWordCard") ||
               child->inherits("CarAssist::CarAssistCard");
    }

    void restoreCards() {
        auto *layer = nativeView(cardLayer);
        auto *parent = nativeView(cluster);
        auto *stack = nativeView(cards);
        cardLayer = nullptr;
        // QtCar can remove or replace the whole cluster during a transition.
        // Only undo the specific move made by this controller.
        if (!layer || !parent || !stack || parent->parentView() != layer ||
            stack->parentView() != layer) return;
        stack->changeParent(parent);
        stack->setFrame(cardFrame);
        auto *above = nativeView(cardAbove);
        auto *below = nativeView(cardBelow);
        if (above && above->parentView() == parent) stack->lower(above);
        else if (below && below->parentView() == parent) stack->raise(below);
        std::fputs("AllPlay: voice cards back in cluster\n", stderr);
    }

    void watchCards() {
        if (cards || !cluster) return;
        // A deleted stack may have been floating. Its replacement still
        // belongs to the cluster and needs its own placement snapshot.
        cardLayer = nullptr;
        for (auto *child : cluster->children()) {
            if (!child->inherits("PrimaryCardContainer") ||
                reinterpret_cast<DisplayView *>(child)->parentView() != nativeView(cluster))
                continue;
            cards = child;
            // Act on the next event-loop turn, outside QtCar's card callbacks.
            observe(child, "cardsChanged()", 8);
            observe(child, "cardDidShow(CardView*)", 8);
            observe(child, "cardDidHide(CardView*)", 8);
            for (auto *card : child->children())
                if (isVoiceCard(card)) observe(card, "visibleFlagChanged(DisplayView*)", 8);
            break;
        }
    }

    bool voiceCardShowing() const {
        auto *stack = reinterpret_cast<PrimaryCardContainer *>(cards.data());
#ifdef ALLPLAY_QTCAR_2026_2_11
        const auto visible = qtcar_optional::readBool(cards.data(), "voiceCardsVisible()",
                                                      "voiceCardsVisible");
        if (!cards || nativeView(cards) != stack) return false;
        if (visible.value_or(false)) return true;
#else
        if (stack->voiceCardsVisible()) return true;
#endif
        // didHide clears the logical flag before the slide-out finishes.
        for (auto *child : cards->children()) {
            if (!isVoiceCard(child)) continue;
            auto *card = reinterpret_cast<DisplayView *>(child);
            if (card->parentView() == stack && card->isVisible(card)) return true;
        }
        return false;
    }

    void syncVoiceCards() {
        if (!presented || !content() || !cluster) return;
        watchCards(); // The host can create or replace the stack after bind.
        if (!cards) return;
        auto *stack = nativeView(cards);
        auto *parent = nativeView(cluster);
        auto *layer = content()->parentView();
        if (cardLayer && stack->parentView() != nativeView(cardLayer))
            cardLayer = nullptr;
        if (!layer || parent->parentView() != layer || !parent->isVisible(layer) ||
            !voiceCardShowing()) {
            if (cardLayer) restoreCards();
            return;
        }
        if (!cardLayer) {
            if (stack->parentView() != parent) return;
            // Voice cards live inside the cluster. Keep their
            // native animation, child hit targets and pass-through background
            // together. Never lift the vehicle visualization above AllPlay.
            const QRect frame = stack->relativePositionRect(layer);
            cardFrame = stack->relativePositionRect(parent);
            if (!frame.isValid() || !cardFrame.isValid()) return;
            touch.cancel();
            cardBelow = reinterpret_cast<QObject *>(stack->getPreviousSibling());
            cardAbove = reinterpret_cast<QObject *>(stack->getNextSibling());
            cardLayer = reinterpret_cast<QObject *>(layer);
            stack->changeParent(layer);
            stack->setFrame(frame);
            std::fputs("AllPlay: native voice cards over fullscreen\n", stderr);
        }
        // Stay below the native menu, climate sheet and camera layers.
        if (stack->parentView() == layer && content()->getNextSibling() != stack)
            stack->raise(content());
    }

    // Keep the cluster below AllPlay and native panels and cameras above it.
    bool checkOverlayOrder() {
        if (placeBelowBlindSpot(theCenterDisplay, content())) {
            auto *current = reinterpret_cast<QObject *>(content()->getPreviousSibling());
            if (cluster != current) {
                restoreCards();
                cards = nullptr;
                cluster = current;
            }
            return true;
        }
        std::fputs("AllPlay: native layer order unavailable, returning to right window\n", stderr);
        restoreContent();
        policy.presentationFailed();
        return false;
    }

    void traceLayer(const char *event, bool moved) {
        DisplayView *view = content();
        if (!view) return;
        const auto now = clock.elapsed();
        const auto size = view->size();
        auto *parent = view->parentView();
        const auto *stack = nativeView(cluster);
        const char *layer = parent == reinterpret_cast<DisplayView *>(window.data()) ? "app" :
            parent == reinterpret_cast<DisplayView *>(theCenterDisplay) ? "center" :
            stack && parent == stack->parentView() ? "cluster_parent" : "other";
        std::fprintf(stderr, "[AllPlayLayer] host=%s layer=%s size=%dx%d visible=%d "
                     "presented=%d after_move_ms=%lld assist_return=%d\n",
                     event, layer, size.width(), size.height(), int(view->isVisible(view)),
                     int(presented), lastLayerChange < 0 ? -1LL : now - lastLayerChange,
                     int(assistReturn != 0));
        if (moved) lastLayerChange = now;
    }

    void presentContent() {
        DisplayView *view = content();
        if (!view || presented) return;
        touch.cancel();
        // The content view follows the AppWindow while it is inside it.
        // Remember that narrow size before moving the view to the center
        // display; contentRect() later reflects the presented size.
        restoreSize = appWindow()->contentRect().size();
        view->changeParent(reinterpret_cast<DisplayView *>(theCenterDisplay));
        constexpr int top = 60, bottom = 100;
        view->setFrame(QRect(0, top, 1920, 1200 - top - bottom));
        presented = true;
        if (!checkOverlayOrder()) return;
        // The previous AppWindow can finish hiding while being detached.
        // Restore visibility only after the view is on its final layer.
        view->show(true);
        traceLayer("expanded", true);
        std::fputs("AllPlay: full width presented at 0,60 1920x1040\n", stderr);
    }

    void restoreContent(bool assist = false) {
        restoreCards();
        DisplayView *view = content();
        if (!presented || !view) return;
        touch.cancel();
        const QSize size = restoreSize.isValid() ? restoreSize
                                                 : appWindow()->contentRect().size();
        view->changeParent(reinterpret_cast<DisplayView *>(window.data()));
        view->setFrame(QRect(QPoint(0, 0), size));
        presented = false;
        if (assist) assistReturn ^= ALLPLAY_ASSIST_RETURN;
        traceLayer("restored", true);
        std::fprintf(stderr, "AllPlay: content back in app window %dx%d\n",
                     size.width(), size.height());
    }

    void dismissCamera() {
        if (camera) QObject::disconnect(camera, nullptr, this, nullptr);
        camera = nullptr;
        watchingCamera = cameraVisible = false;
        policy.cameraDismissed(clock.elapsed());
    }

    // QtCar may still be assigning foreground, geometry and popup state
    // inside a signal. Coalesce changes and act on the next event-loop turn.
    void refreshSoon() {
        if (applying) { refreshAfterApply = true; return; }
        if (!refresh.isActive()) refresh.start(0, this);
    }

    // This display connection belongs to the controller. Drain it even for
    // unrelated root properties and our own layout writes, without running
    // the window policy for those notifications.
    void drainNotifications() {
        while (XPending(d)) {
            XEvent ev;
            XNextEvent(d, &ev);
            if (ev.type != PropertyNotify || ev.xproperty.window != DefaultRootWindow(d)) continue;
            if (ev.xproperty.atom == restoreSettings || ev.xproperty.atom == fixedSizeSetting)
                preferencesChanged = true;
            if (ev.xproperty.atom == otaStatus && ev.xproperty.state == PropertyDelete)
                lastOtaStatus[0] = ~0UL; // Republish for a replacement viewer.
            if (ev.xproperty.atom == geofenceSwitch) nextUpdateCheck = 0;
            if (ev.xproperty.atom == request && ev.xproperty.state == PropertyNewValue)
                requestPending = true;
        }
    }

    int qt_metacall(QMetaObject::Call call, int id, void **args) override {
        id = QObject::qt_metacall(call, id, args);
        if (id < 0 || call != QMetaObject::InvokeMetaMethod) return id;
        if (id == 0 && args && args[1] && window && theAppViewManager) {
            auto *popup = reinterpret_cast<QObject *>(*static_cast<PopupView **>(args[1]));
            touch.cancel();
            coveredExpand = false;
            if (popup && (popup->inherits("CameraPopup") || popup->inherits("CameraPopupV2"))) {
                if (camera != popup) {
                    if (camera) QObject::disconnect(camera, nullptr, this, nullptr);
                    camera = popup;
                    if (!observe(popup, "popupDismissed(PopupView*)", 1))
                        observe(popup, "popupDismissed()", 1);
                }
                cameraVisible = false;
                cameraLastActive = clock.elapsed();
                watchingCamera = true;
                policy.cameraShown(state(), clock.elapsed());
                refreshSoon();
            } else if (popup) {
                if (!blockers.contains(popup)) blockers.append(popup);
                inspectPopups = true;
                nextUpdateCheck = 0;
                refreshSoon();
                watchUpdatePrompt(popup);
            }
        } else if (id == 1 && sender() == camera.data()) {
            dismissCamera();
            refreshSoon();
        } else if (id == 2) {
            refreshSoon();
        } else if (id == 3 || id == 4) {
            // QtCar only supplies contacts owned by this view. If a popup
            // leaves the toolbar exposed, allow only its expand action.
            if (!watchingCamera && (blockers.isEmpty() || coveredExpand))
                touch.update(content(), id == 3, coveredExpand);
        } else if (id == 5) {
            touch.cancel();
        } else if (id == 6) {
            drainNotifications();
            if (requestPending || preferencesChanged) refreshSoon();
        } else if (id == 7) {
            touch.cancel();
            recheckLayers = true;
            refreshSoon();
        } else if (id == 8) {
            if (presented) refreshSoon();
        } else if (id == 9) {
            updateSuppression.flagChanged(sender());
            nextUpdateCheck = 0;
            refreshSoon();
        } else if (id == 10) {
            hideSchedulerBeforePaint(sender());
        } else if (id == 11) {
            // Remember short pulses and clears even when Qt coalesces two
            // changes into one layout pass. Never resize inside the signal.
            pendingWarnings |= policy.observeWarnings(currentWarnings());
            refreshSoon();
        }
        return id - 12;
    }

    QList<unsigned> takeRequests(bool poll) {
        QList<unsigned> actions;
        drainNotifications();
        // A connected notifier does not guarantee delivery. Also read the
        // property on each 100 ms tick, but not on every queued UI refresh.
        if (!requestPending && !poll) return actions;
        const bool notified = requestPending;
        requestPending = false;
        Atom type;
        int format;
        unsigned long count, extra;
        unsigned char *data = nullptr;
        // Read and delete in one X request. A late notification for the
        // same batch will find an empty property and cannot replay it.
        if (XGetWindowProperty(d, DefaultRootWindow(d), request, 0, 8, True, XA_CARDINAL,
                &type, &format, &count, &extra, &data) == Success && data) {
            if (type == XA_CARDINAL && format == 32 && !extra) {
                const auto *values = reinterpret_cast<unsigned long *>(data);
                for (unsigned long i = 0; i < count; ++i) {
                    if (values[i] == ALLPLAY_EXPAND || values[i] == ALLPLAY_SHRINK)
                        actions.append(unsigned(values[i]));
                }
            } else if (type != None) XDeleteProperty(d, DefaultRootWindow(d), request);
        }
        if (data) XFree(data);
        if (!actions.isEmpty())
            std::fprintf(stderr, "[AllPlayRequest] source=%s count=%d\n",
                         notified ? "notify" : "poll", int(actions.size()));
        return actions;
    }

    // AllPlay stays underneath the native strip at its original size.
    // Never write a gear request, change visibility or synthesize a release.
    void checkGearStrip(const WindowState &s) {
        if (!s.presented || !s.active || !s.settled || !s.allowed || s.covered ||
            s.needsCluster() || watchingCamera || !theTouchDevice ||
            (s.gear != Gear::Park && s.gear != Gear::Drive)) {
            gearStrip = {};
            return;
        }
        const QVariant shown = readQtCarValue("GUI_gearSliderShowing");
        if (shown.userType() != qMetaTypeId<bool>()) {
            gearStrip = {};
            return;
        }
        const bool visible = shown.toBool();
        bool temporary = false;
        if (visible && readQtCarValue("GUI_gearStripForceShowRequest").toBool() &&
            !readQtCarValue("GUI_controlsDrawerVizVisible").toBool()) {
            const QVariant required = readQtCarValue("VAPI_gearStripEnable");
            temporary = required.userType() == qMetaTypeId<bool>() && !required.toBool();
        }
        if (!gearStrip.expired(s.gear, visible, temporary,
                               temporary && theTouchDevice->findActiveTouchId() >= 0,
                               clock.elapsed())) return;
        // Use the native timer's own slot. QtCar reevaluates every display
        // condition, including a gateway request arriving during this tick.
        auto *panel = reinterpret_cast<QObject *>(PRNDSidePanel::getPRNDSlidePanel());
        if (panel && panel->inherits("PRNDSidePanel") &&
            QMetaObject::invokeMethod(panel, "resetUserForceOpen", Qt::DirectConnection))
            std::fputs("AllPlay: idle gear strip, released temporary opening\n", stderr);
    }

    void publish(const WindowState &s) {
        // The title bar belongs to QtCar. Never infer content height from the
        // outer AppWindow, or report a requested size before layout completes.
        QSize size = contentSize();
        // While presenting, wait until setFrame has reached the content view.
        const bool waiting = presented && size.width() <= 1180;
        ExpandBlock block;
        // QtCar needs the actual X11 size transition to bind a fresh layer
        // on re-open. Retaining the phone layout must not reset the toolbar.
        const bool wideVideo = publishedSize == QSize(1920, 1040) ||
                               (publishedFlags & ALLPLAY_KEEP_WIDE_VIDEO);
        unsigned flags = policy.flags(s, &block, wideVideo);
        if (touch.enabled()) flags |= ALLPLAY_MULTITOUCH;
        flags |= assistReturn;
        const bool invalid = size.width() < 1180 || size.width() > 1920 ||
                             size.height() < 840 || size.height() > 1200;
        coveredExpand = s.covered && !waiting && !invalid && (flags & ALLPLAY_CAN_EXPAND);
        if (s.covered && !coveredExpand) touch.cancel();
        const bool send = !waiting && !invalid && (size != publishedSize || flags != publishedFlags);
        expandTrace.record(s, block, flags, publishedFlags, waiting, invalid, send, clock.elapsed());
        if (!send) return;
        std::fprintf(stderr, "AllPlay: layout %dx%d flags=%u\n",
                     size.width(), size.height(), flags);
        traceLayer("publish", false);
        std::fprintf(stderr, "[AllPlayLayer] layout=%dx%d previous=%dx%d assist=%d driver_alert=%d active=%d "
                     "allowed=%d settled=%d covered=%d camera=%d\n", size.width(), size.height(),
                     publishedSize.width(), publishedSize.height(), int(s.parkAssist()), int(s.driverAlert()), int(s.active),
                     int(s.allowed), int(s.settled), int(s.covered), int(watchingCamera));
        unsigned long values[] = {unsigned(size.width()), unsigned(size.height()), flags};
        XChangeProperty(d, DefaultRootWindow(d), layout, XA_CARDINAL, 32, PropModeReplace,
                        reinterpret_cast<unsigned char *>(values), 3);
        XFlush(d);
        publishedSize = size;
        publishedFlags = flags;
    }

    void timerEvent(QTimerEvent *event) override {
        refresh.stop();
        if (applying) return;
        if (!window || QCoreApplication::closingDown()) { deleteLater(); return; }
        const bool firstPass = !d;
        if (firstPass || event->timerId() == layoutTimerId) {
            const bool restoring = wifiResume.restoring();
            wifiResume.sync(restoring, restoring ? booleanFlag("LINK_wifiUserSelectedEnabled") : -1);
        }
        if (firstPass && !bind()) return;
        QPointer<QObject> guard(this);
        applying = true;
        checkUpdatePrompt();
        if (!guard) return;
        if (!window || !center || !theAppViewManager || !theCenterDisplay) { deleteLater(); return; }
        if (!clusterNotifications && clock.elapsed() >= nextNotificationCheck) {
            clusterNotifications = findClusterNotifications(center);
            nextNotificationCheck = clock.elapsed() + 1000;
            if (clusterNotifications)
                tryObserve(clusterNotifications, "visibleIconIdChanged(QVariant)", 11, Qt::AutoConnection);
        }
        for (int i = blockers.size()-1; i >= 0; --i) {
            auto *popup = reinterpret_cast<PopupView *>(blockers.at(i).data());
            if (!popup || !popup->isPopupActive()) blockers.removeAt(i);
        }
        if (watchingCamera) {
            auto *popup = reinterpret_cast<PopupView *>(camera.data());
            // isPopupActive() can drop during the exit animation. Prefer
            // popupDismissed, with a grace period for a missed notification
            // or a popup cancelled before first paint.
            if (popup && popup->isPopupActive()) {
                cameraVisible = true;
                cameraLastActive = clock.elapsed();
            } else if (popup && !blockers.isEmpty()) {
                // A stacked popup can temporarily take the camera's place.
                cameraLastActive = clock.elapsed();
            } else if (!popup || clock.elapsed() - cameraLastActive >= (cameraVisible ? 600 : 1000)) {
                dismissCamera();
            }
        }
        auto actions = takeRequests(firstPass || event->timerId() == layoutTimerId);
        if (preferencesChanged) readPreferences();
        if (actions.isEmpty()) actions.append(0);
        for (unsigned requestCode : actions) {
            apply(requestCode);
            if (!guard) return;
            if (!window || !center || !theAppViewManager || !theCenterDisplay) {
                deleteLater();
                return;
            }
        }
        checkLauncher();
        if (!guard) return;
        applying = false;
        // A synchronous Xlib call can buffer a notification and leave the
        // socket empty, so no further activated(int) would wake us for it.
        if (XQLength(d)) drainNotifications();
        if (refreshAfterApply || requestPending || preferencesChanged) refreshSoon();
        refreshAfterApply = false;
    }

    void apply(unsigned requestCode) {
        WindowState s = state();
        if ((hadForeground && !s.active) || s.gear == Gear::Reverse ||
            (s.covered && !coveredExpand) || watchingCamera)
            touch.cancel();
        hadForeground = s.active;
        // A centered content view is only valid while AllPlay is the allowed,
        // uncovered foreground app in P or D. Give the display back to its
        // window before a popup, camera or another app can be drawn below it.
        if (presented && ((s.gear != Gear::Park && s.gear != Gear::Drive) || !s.active || !s.allowed ||
                          s.covered || !camera.isNull())) {
            restoreContent(!policy.sizeFixed() && s.needsCluster());
            if (appWindow()->contentRect().width() > 1180)
                theCenterDisplay->maximizeAppWindow(name, false);
            s = state();
        }
        if (presented && (!cluster || recheckLayers || readQtCarValue(blindSpotShowing).toBool())) {
            recheckLayers = false;
            if (!checkOverlayOrder()) s = state();
        }
        const Layout previous = policy.savedLayout();
        const bool deferred = policy.fullRequestPending();
        if (pendingWarnings & ~s.warnings) {
            s.warnings |= pendingWarnings;
            refreshSoon(); // Recheck the clear and start the configured delay.
        }
        pendingWarnings = 0;
        const Action action = policy.update(s, requestCode, clock.elapsed());
        if (requestCode || deferred != policy.fullRequestPending()) {
            const char *command = requestCode == ALLPLAY_EXPAND ? "expand" :
                                  requestCode == ALLPLAY_SHRINK ? "shrink" : "refresh";
            std::fprintf(stderr, "[AllPlayRequest] command=%s legacyFullRequested=%d present=%d\n",
                         command, int(policy.fullRequestPending()), int(action == Action::Present));
        }
        if (previous != policy.savedLayout()) saveLayout();
        if (action == Action::Present) {
            QPointer<QObject> guard(this);
            presentContent();
            if (!guard || !window || !center || !theAppViewManager || !theCenterDisplay) return;
            s = state();
            if (presented && !s.wide) refreshSoon();
        } else if (action == Action::Shrink || action == Action::Dismiss) {
            const bool assist = !policy.sizeFixed() && s.needsCluster();
            if (assist && action == Action::Shrink)
                std::fprintf(stderr, "AllPlay: %s active, right window\n",
                             s.driverAlert() ? "driver alert" : "park assist");
            if (presented) {
                restoreContent(assist);
                s = state();
            }
        }
        if (presented) syncVoiceCards();
        publish(s);
        checkGearStrip(s);
        switch (action) {
        case Action::Select:
            theAppViewManager->selectApp(name);
            break;
        case Action::Dismiss:
            theAppViewManager->dismissApp(name);
            break;
        case Action::Shrink:
            if (appWindow()->contentRect().width() > 1180)
                theCenterDisplay->maximizeAppWindow(name, false);
            break;
        case Action::Present:
        case Action::Idle: break;
        }
    }
public:
    LayoutController(AppWindow *app, DisplayView *content, std::uintptr_t guiBase)
        : QObject(reinterpret_cast<QObject *>(content)),
          window(reinterpret_cast<QObject *>(app)),
          contentObject(reinterpret_cast<QObject *>(content)), contentView(content),
          stagedUpdate(guiBase),
          geofence(guiBase),
          wifiResume(findWifiResumeMask(guiBase)),
          inputs(installQtCarInputs(contentObject)) {
        clock.start();
        layoutTimerId = startTimer(100);
        refreshSoon();
    }
    ~LayoutController() override {
        stagedUpdate.sync(false);
        geofence.sync(false);
        if (!QCoreApplication::closingDown()) {
            updateSuppression.sync(false);
            if (hiddenPrompt) {
                QObject::disconnect(hiddenPrompt, nullptr, this, nullptr);
                restoreHiddenPrompt();
            }
            if (updateButton && center && center.data() == reinterpret_cast<QObject *>(theCenterDisplay)) {
                QObject::disconnect(updateButton, nullptr, this, nullptr);
                syncUpdateButton(integerValue(update_prompt::statusIcon), false);
            }
            restoreCards();
        }
        delete requestNotifier;
        if (d) {
            touch.cancel();
            XDeleteProperty(d, DefaultRootWindow(d), layout);
            XCloseDisplay(d);
        }
    }
};
} // namespace

void installAllPlayLayout(AppWindow *window, DisplayView *content, std::uintptr_t guiBase) {
    new LayoutController(window, content, guiBase);
}
