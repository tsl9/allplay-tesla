#include "qtcar_window.h"
#include <QtCore/QCoreApplication>

namespace allplay {
QObject *findClusterNotifications(QObject *center) {
    // ClusterCriticalNotifications is a separate stack derived from this one.
    for (auto *view : center->findChildren<ClusterNotifications *>()) {
        auto *object = reinterpret_cast<QObject *>(view);
        if (object->metaObject() == &ClusterNotifications::staticMetaObject) return object;
    }
    return nullptr;
}

bool hasCollisionNotification(QObject *notifications) {
    if (!notifications || notifications->metaObject() != &ClusterNotifications::staticMetaObject)
        return false;
    // The visualization has a separate FCW notification. Match the native
    // key including style and id. Other warnings can share the same icon.
    constexpr auto icon = AlertIcon(0x12);
    auto *stack = reinterpret_cast<ClusterNotifications *>(notifications);
    const auto entries = stack->findNotifications(icon);
    if (entries.isEmpty()) return false;
    const auto title = QCoreApplication::translate("ClusterNotificationsController",
                                                   "Forward Collision Warning");
    return entries.contains(ClusterNotifications::toNotificationString(
        title, QString(), icon, ClusterNotifications::NotificationStyle(0), QString()));
}

bool placeBelowBlindSpot(DisplayView *center, DisplayView *content) {
    if (!center || !content) return false;
    auto *popups = center->getSubViewByUIMarkupName(QString::fromLatin1("popups"), false);
    auto *vital = center->getSubViewByUIMarkupName(QString::fromLatin1("vitalPopups"), false);
    if (!popups || !vital || popups == content || vital == content ||
        popups->parentView() != center || vital->parentView() != center ||
        !vital->isInFrontOf(popups)) return false;
    auto *parent = content->parentView();
    if (parent != center && parent != popups) return false;

    // Model3CenterDisplay puts ClusterWindow just below M3HVACPopup in
    // "popups". The status bar also opens its drop-downs in this layer.
    // Move only AllPlay, immediately above the vehicle visualization.
    DisplayView *cluster = nullptr;
    for (auto *child : reinterpret_cast<QObject *>(popups)->children()) {
        if (child->inherits("ClusterWindow")) {
            cluster = reinterpret_cast<DisplayView *>(child);
            break;
        }
    }
    if (!cluster)
        cluster = popups->getSubViewByUIMarkupName(QString::fromLatin1("ClusterWindow"), false);
    if (!cluster || cluster == content || cluster->parentView() != popups) return false;

    if (parent == center) {
        const QRect frame = content->relativePositionRect(center);
        const QRect bounds = popups->relativePositionRect(center);
        if (!frame.isValid() || !bounds.contains(frame)) return false;
        content->changeParent(popups);
        content->setFrame(frame.translated(-bounds.topLeft()));
    }
    if (cluster->getNextSibling() != content) content->raise(cluster);
    return content->parentView() == popups && cluster->getNextSibling() == content;
}
} // namespace allplay
