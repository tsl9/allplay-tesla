#pragma once
#include <QtCore/QObject>
#include <QtCore/QRect>
#include <QtCore/QSize>
#include <QtCore/QString>
#include <QtCore/QStringList>
#include <cstdint>

// Declarations shared by the native QtCar adapter translation units. These
// are handles to host objects. Do not reproduce or access any data members.
enum TouchGesture : int { PairTouches = 1 };
class DataValue;
class DisplayView {
public:
    DisplayView(DisplayView *, const char *);
    ~DisplayView();
    enum TouchBehavior : int { SingleTouch = 2 };
    void show(bool);
    void setViewName(const QString &);
    void setTouchBehavior(TouchBehavior, bool);
    void setTouchGesture(TouchGesture, bool);
    void autoResizeToParent(const QRectF &);
    void changeParent(DisplayView *);
    DisplayView *parentView() const;
    DisplayView *getSubViewByUIMarkupName(const QString &, bool);
    DisplayView *getNextSibling();
    DisplayView *getPreviousSibling();
    bool isVisible(DisplayView *);
    bool isChildOf(DisplayView *) const;
    DataValue *valueSource();
    bool isInFrontOf(const DisplayView *) const;
    void raise(DisplayView *);
    void lower(DisplayView *);
    void setFrame(QRect);
    QSize size() const;
    void setCanClearKeyFocus(bool, bool);
    void layout();
    void placeRecursively();
    QRect relativePositionRect(DisplayView *) const;
};
class AppWindow : public DisplayView {
public:
    QRect contentRect() const;
    void showControls(bool);
    bool appIsAllowed() const;
};

enum class AlertIcon : int;
class ClusterNotifications {
public:
    static const QMetaObject staticMetaObject;
    enum ClusterType : int {};
    enum NotificationStyle : int {};
    ClusterNotifications(DisplayView *, ClusterType);
    ~ClusterNotifications();
    QStringList findNotifications(AlertIcon);
    static QString toNotificationString(const QString &, const QString &, AlertIcon,
                                        NotificationStyle, const QString &);
};

void installAllPlayLayout(AppWindow *window, DisplayView *content, std::uintptr_t guiBase);

namespace allplay {
QObject *findClusterNotifications(QObject *center);
bool hasCollisionNotification(QObject *notifications);
bool placeBelowBlindSpot(DisplayView *center, DisplayView *content);
}
