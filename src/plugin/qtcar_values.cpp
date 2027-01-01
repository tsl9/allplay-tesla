// The AllPlayView loader checks for the configured x86-64 QtCar ABI.
// Use the host's locked, validity-aware variant() on the actual data type.
#include "qtcar_inputs.h"
#include <QtCore/QObject>
#include <dlfcn.h>

class DataValueManager {
public:
    static DataValueManager *instance();
    QObject *findValue(const QString &);
};
template<class T> class TypedDataValue {
public:
    QVariant variant() const;
};
class BoolDataValueHolder;
template<> class TypedDataValue<BoolDataValueHolder> {
public:
    QVariant variant() const;
    void setValue(const bool &);
};
class ShiftStateDataValueDataHolder;
class AutopilotHandsOnStateDataValueDataHolder;
class CollisionWarningDataValueDataHolder;
class ADDWSystemStatusDataValueDataHolder;
class DDAWSystemStatusDataValueDataHolder;
#ifdef ALLPLAY_QTCAR_NATIVE
namespace VehicleUtils { bool isGearValid(); }
#endif
class SteeringWheelControlsModeDataValueDataHolder;
class MessageDisplayStateDataValueDataHolder;
template<class T, QVariant::Type, T (QVariant::*)(bool *) const> class DataValueRealData;
template<class T, QVariant::Type, T (QVariant::*)(bool *) const> class DataValueNumericData;

namespace allplay {
namespace {
template<class Holder> QVariant read(QObject *object) {
    return reinterpret_cast<const TypedDataValue<Holder> *>(object)->variant();
}
}

QObject *findQtCarValue(const char *name, const char **origin) {
    // Callers only pass literal names of QtCar data values. Some builds
    // register a different internal path from the public symbol name.
    auto *value = DataValueManager::instance()->findValue(QString::fromLatin1(name));
    if (value) {
        if (origin) *origin = "registry";
        return value;
    }
    value = static_cast<QObject *>(dlsym(RTLD_DEFAULT, name));
    if (origin) *origin = value ? "symbol" : "missing";
    return value;
}

void UpdatePromptSuppression::flagChanged(QObject *sender) {
    // QtCar may clear and then set the flag itself before the next poll.
    if (sender && sender == owned.data() && !read<BoolDataValueHolder>(sender).toBool())
        owned = nullptr;
}

void UpdatePromptSuppression::sync(bool enabled) {
    if (!enabled && !owned) return;
    auto *flag = findQtCarValue(key);
    if (!flag || !flag->inherits("BoolDataValue") || (!enabled && flag != owned.data())) return;
    auto *value = reinterpret_cast<TypedDataValue<BoolDataValueHolder> *>(flag);
    const QVariant current = value->variant();
    if (current.type() != QVariant::Bool) return;
    if (!enabled) owned = nullptr;
    if (current.toBool() == enabled) return;
    // The host can reset this flag when it stages a new version. A flag
    // that was already set before we enabled blocking belongs to QtCar.
    if (enabled) owned = flag;
    value->setValue(enabled);
}

QVariant readQtCarValue(const char *name, const char **issue) {
    auto *value = findQtCarValue(name);
    if (issue) *issue = value ? nullptr : "not_found";
    if (!value) return {};
    if (value->inherits("BoolDataValue")) return read<BoolDataValueHolder>(value);
    if (value->inherits("RealDataValue"))
        return read<DataValueRealData<double, QVariant::Double, &QVariant::toDouble>>(value);
    if (value->inherits("IntDataValue"))
        return read<DataValueNumericData<int, QVariant::Int, &QVariant::toInt>>(value);
    if (value->inherits("UintDataValue"))
        return read<DataValueNumericData<uint, QVariant::UInt, &QVariant::toUInt>>(value);
    if (value->inherits("ShiftStateDataValue")) {
#ifdef ALLPLAY_QTCAR_NATIVE
        if (!VehicleUtils::isGearValid()) return {};
#endif
        return read<ShiftStateDataValueDataHolder>(value);
    }
    if (value->inherits("SteeringWheelControlsModeDataValue"))
        return read<SteeringWheelControlsModeDataValueDataHolder>(value);
    if (value->inherits("MessageDisplayStateDataValue"))
        return read<MessageDisplayStateDataValueDataHolder>(value);
    if (value->inherits("AutopilotHandsOnStateDataValue"))
        return read<AutopilotHandsOnStateDataValueDataHolder>(value);
    if (value->inherits("CollisionWarningDataValue"))
        return read<CollisionWarningDataValueDataHolder>(value);
#ifndef ALLPLAY_QTCAR_2026_2_11
    if (value->inherits("ADDWSystemStatusDataValue"))
        return read<ADDWSystemStatusDataValueDataHolder>(value);
#endif
    if (value->inherits("DDAWSystemStatusDataValue"))
        return read<DDAWSystemStatusDataValueDataHolder>(value);
    if (issue) *issue = "unsupported_type";
    return {};
}
} // namespace allplay
