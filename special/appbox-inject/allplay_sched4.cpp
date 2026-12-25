// QtCar infoz lab: schedule registration on the Qt event loop from a ptrace
// call. The timer slot then calls the host's own UI API in a normal event
// context (not inside the interrupted X11 ioctl).
#include "allplay_sched4.h"
#include <QTimer>
#include <QString>
#include <QSharedPointer>
#include <QList>
#include <cstdarg>
#include <cstdio>

class AppWidget; class AppView; class AppWindow; class AppInfo; class AppLauncherInfo;
class CenterDisplay {
public:
    enum DismissBehavior : int { Standard = 7 };
    void discoverApps(bool);
    void addAppView(AppWindow *, AppWidget *);
    void addLauncherToBars(QSharedPointer<AppLauncherInfo>);
};
class AppManager {
public:
    int getAppCount();
    AppInfo *getApp(const QString &);
    AppWindow *getAppWindow(const QString &, bool);
};
class AppViewManagerCoriander { public: AppView *appByName(const QString &); };
class AppLauncherInfo {
public:
    static QSharedPointer<AppLauncherInfo> makeApp(AppView *, CenterDisplay::DismissBehavior);
    void setIconFilepath(const QString &);
};
class AppLauncher {
public:
    void addLauncher(QSharedPointer<AppLauncherInfo>, bool);
    QSharedPointer<const AppLauncherInfo> getLauncherInfo(const QString &);
    void setLauncherAvailable(const QString &);
    void updateVisibleIcons();
};
extern CenterDisplay *theCenterDisplay;
extern AppManager *theAppManager;
extern AppViewManagerCoriander *theAppViewManager;

static void logf(const char *fmt, ...) {
    char b[1024];
    va_list ap; va_start(ap, fmt); vsnprintf(b, sizeof b, fmt, ap); va_end(ap);
    fprintf(stderr, "allplay-sched4: %s\n", b); fflush(stderr);
}
static int attempts = 0;
static bool done = false;

void AllPlayWaker4::attempt() {
    if (done) return;
    ++attempts;
    if (!theCenterDisplay || !theAppManager || !theAppViewManager) {
        logf("attempt %d: globals null cd=%p am=%p avm=%p", attempts,
             (void *)theCenterDisplay, (void *)theAppManager, (void *)theAppViewManager);
        QTimer::singleShot(1000, this, SLOT(attempt()));
        return;
    }
    const QString name = QString::fromLatin1("AllPlay");
    int count = theAppManager->getAppCount();
    AppInfo *ai = theAppManager->getApp(name);
    logf("attempt %d: count=%d ai=%p", attempts, count, (void *)ai);
    if (!ai) {
        theCenterDisplay->discoverApps(false);
        count = theAppManager->getAppCount();
        ai = theAppManager->getApp(name);
        logf("after discoverApps count=%d ai=%p", count, (void *)ai);
    }
    if (!ai) { QTimer::singleShot(2000, this, SLOT(attempt())); return; }

    AppWindow *w = theAppManager->getAppWindow(name, true);
    logf("getAppWindow=%p", (void *)w);
    if (!w) { QTimer::singleShot(2000, this, SLOT(attempt())); return; }

    theCenterDisplay->addAppView(w, (AppWidget *)0);
    logf("addAppView returned");
    AppView *v = theAppViewManager->appByName(name);
    logf("appByName=%p", (void *)v);
    if (!v) { QTimer::singleShot(2000, this, SLOT(attempt())); return; }

    QSharedPointer<AppLauncherInfo> info = AppLauncherInfo::makeApp(v, CenterDisplay::Standard);
    logf("makeApp null=%d", info.isNull() ? 1 : 0);
    if (info.isNull()) { QTimer::singleShot(2000, this, SLOT(attempt())); return; }
#ifndef ALLPLAY_QTCAR_2026_2_11
    // The 2026.2.11 firmware has no exported setIconFilepath. The launcher
    // reads the icon from app.conf instead.
    info->setIconFilepath(QString::fromLatin1("/usr/tesla/UI/apps/AllPlayView/allplay.png"));
#endif

    AppLauncher *launcher = 0;
    QObject *centerObj = reinterpret_cast<QObject *>(theCenterDisplay);
    const QList<QObject *> children = centerObj->children();
    for (int i = 0; i < children.size(); ++i)
        if (children.at(i)->inherits("AppLauncher")) { launcher = reinterpret_cast<AppLauncher *>(children.at(i)); break; }
    logf("AppLauncher=%p", (void *)launcher);
    if (!launcher) { QTimer::singleShot(2000, this, SLOT(attempt())); return; }

    const bool existed = !launcher->getLauncherInfo(name).isNull();
    logf("exists before=%d", existed ? 1 : 0);
    if (!existed) theCenterDisplay->addLauncherToBars(info);
    logf("after addLauncherToBars exists=%d", launcher->getLauncherInfo(name).isNull() ? 0 : 1);
    launcher->setLauncherAvailable(name);
    launcher->updateVisibleIcons();
    done = true;
    logf("REGISTERED entry now=%d", launcher->getLauncherInfo(name).isNull() ? 0 : 1);
}

extern "C" __attribute__((visibility("default"))) int allplay_schedule() {
    logf("allplay_schedule called");
    static AllPlayWaker4 *waker = 0;
    if (!waker) waker = new AllPlayWaker4();
    QTimer::singleShot(0, waker, SLOT(attempt()));
    return 1;
}

#include "moc_allplay_sched4.cpp"
