#pragma once
#include <QtCore/QMetaMethod>
#include <QtCore/QObject>
#include <QtCore/QThread>
#include <QtCore/QVariant>
#include <cstring>
#include <initializer_list>
#include <optional>

namespace allplay::qtcar_optional {
struct ShiftSource {
    QObject *object = nullptr;
    const char *address = "skipped";
    const char *type = "skipped";
    const char *className = "skipped";
};

// The registry can return a different object. Do not inspect it as the
// host's ShiftStateDataValue unless its identity matches the imported object.
inline ShiftSource checkShiftSource(QObject *found, const void *expected) {
    if (!found) return {};
    if (static_cast<const void *>(found) != expected) return {nullptr, "mismatch"};
    const bool matches = found->inherits("ShiftStateDataValue");
    return {matches ? found : nullptr, "match", matches ? "match" : "mismatch",
            found->metaObject()->className()};
}

enum class SignalAttempt { Skipped, Missing, Rejected, Connected };

inline const char *signalStatus(SignalAttempt attempt) {
    switch (attempt) {
    case SignalAttempt::Skipped: return "skipped";
    case SignalAttempt::Missing: return "missing";
    case SignalAttempt::Rejected: return "rejected";
    case SignalAttempt::Connected: return "connected";
    }
    return "unknown";
}

struct LayoutSubscriptions {
    const char *visibility = nullptr;
    bool permission = false;
    const char *shift = nullptr;
    SignalAttempt generic = SignalAttempt::Skipped;
    SignalAttempt typed = SignalAttempt::Skipped;

    SignalAttempt shiftConnection() const {
        if (shift) return SignalAttempt::Connected;
        if (generic == SignalAttempt::Rejected || typed == SignalAttempt::Rejected)
            return SignalAttempt::Rejected;
        return generic;
    }
};

// Keep the original window state signal on hosts offering both signatures.
// Probe each source independently and subscribe only once per notification.
template<class Watch>
LayoutSubscriptions watchLayout(QObject *view, QObject *shift, Watch watch) {
    LayoutSubscriptions result;
    if (view) {
        for (const char *signature : {"appStateChanged(State)", "appVisibleStateChanged(AppVisibleState)"}) {
            if (watch(view, signature) == SignalAttempt::Connected) {
                result.visibility = signature;
                break;
            }
        }
        result.permission = watch(view, "appIsAllowedChanged(CorianderAppView*)") == SignalAttempt::Connected;
    }
    if (shift) {
        constexpr auto generic = "valueChanged(DataValue*)";
        constexpr auto typed = "ShiftStateDataValueChanged(ShiftStateDataValue*)";
        result.generic = watch(shift, generic);
        if (result.generic == SignalAttempt::Connected) result.shift = generic;
        else {
            result.typed = watch(shift, typed);
            if (result.typed == SignalAttempt::Connected) result.shift = typed;
        }
    }
    return result;
}

// Call only a known, public, zero-argument bool getter on a live UI object.
// Qt 4 does not expose ordinary C++ members through its meta-object.
inline std::optional<bool> readBool(QObject *object, const char *signature, const char *property) {
    if (!object || object->thread() != QThread::currentThread()) return {};
    const auto *meta = object->metaObject();
    const int methodIndex = meta->indexOfMethod(signature);
    if (methodIndex >= 0) {
        const auto method = meta->method(methodIndex);
        if (method.access() == QMetaMethod::Public &&
            (method.methodType() == QMetaMethod::Method || method.methodType() == QMetaMethod::Slot) &&
            method.typeName() && !std::strcmp(method.typeName(), "bool") &&
            method.parameterTypes().isEmpty()) {
            bool value = false;
            if (method.invoke(object, Qt::DirectConnection, Q_RETURN_ARG(bool, value))) return value;
            return {};
        }
    }
    const int propertyIndex = meta->indexOfProperty(property);
    if (propertyIndex < 0) return {};
    const auto field = meta->property(propertyIndex);
    if (!field.isReadable() || field.type() != QVariant::Bool) return {};
    const QVariant result = field.read(object);
    if (result.type() != QVariant::Bool) return {};
    return result.toBool();
}
} // namespace allplay::qtcar_optional
