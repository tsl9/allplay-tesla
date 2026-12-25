#pragma once
#include <QtCore/QPointer>
#include <QtCore/QVariant>

class QObject;

namespace allplay {
class VehicleLink;
QObject *findQtCarValue(const char *name, const char **origin = nullptr);
QVariant readQtCarValue(const char *name, const char **issue = nullptr);
// Only undo changes made to the same native reminder flag by this view.
class UpdatePromptSuppression {
    QPointer<QObject> owned;
public:
    static constexpr const char *key = "GUI_suppressSoftwareUpdatePopup";
    void flagChanged(QObject *sender);
    void sync(bool enabled);
};
// The input bridge and its link live with parent on the Qt thread.
const VehicleLink &installQtCarInputs(QObject *parent);
} // namespace allplay
