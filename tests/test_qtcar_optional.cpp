// Uses only QtCore. No display server, QtCar process or firmware data required.
#include "qtcar_optional.h"
#include <QtCore/QAbstractListModel>
#include <QtCore/QTimer>
#include <cassert>

using allplay::qtcar_optional::readBool;
using allplay::qtcar_optional::watchLayout;
using allplay::qtcar_optional::SignalAttempt;

static void shiftSourceChecks() {
    using allplay::qtcar_optional::checkShiftSource;
    QObject found, other;
    auto source = checkShiftSource(nullptr, &other);
    assert(!source.object && !std::strcmp(source.address, "skipped") &&
           !std::strcmp(source.type, "skipped"));
    source = checkShiftSource(&found, &other);
    assert(!source.object && !std::strcmp(source.address, "mismatch") &&
           !std::strcmp(source.type, "skipped"));
    source = checkShiftSource(&found, &found);
    assert(!source.object && !std::strcmp(source.address, "match") &&
           !std::strcmp(source.type, "mismatch") && !std::strcmp(source.className, "QObject"));
}

static SignalAttempt available(bool present) {
    return present ? SignalAttempt::Connected : SignalAttempt::Missing;
}

static void layoutSubscriptions() {
    QObject view, shift;
    // If both alternatives exist, keep the original window signal and take
    // only the generic commit notification. Permission is independent.
    unsigned connections = 0;
    auto bound = watchLayout(&view, &shift, [&](QObject *, const char *) {
        ++connections;
        return SignalAttempt::Connected;
    });
    assert(connections == 3 && bound.permission);
    assert(bound.visibility && !std::strcmp(bound.visibility, "appStateChanged(State)"));
    assert(bound.shift && !std::strcmp(bound.shift, "valueChanged(DataValue*)"));
    assert(bound.generic == SignalAttempt::Connected && bound.typed == SignalAttempt::Skipped);
    assert(bound.shiftConnection() == SignalAttempt::Connected);

    // A visibility-only host still gets the generic DataValue notification.
    bound = watchLayout(&view, &shift, [&](QObject *source, const char *signature) {
        if (source == &shift) return available(!std::strcmp(signature, "valueChanged(DataValue*)"));
        assert(source == &view);
        return available(!std::strcmp(signature, "appVisibleStateChanged(AppVisibleState)") ||
                         !std::strcmp(signature, "appIsAllowedChanged(CorianderAppView*)"));
    });
    assert(bound.visibility && !std::strcmp(bound.visibility, "appVisibleStateChanged(AppVisibleState)"));
    assert(bound.permission && bound.shift && !std::strcmp(bound.shift, "valueChanged(DataValue*)"));

    bound = watchLayout(&view, &shift, [&](QObject *source, const char *signature) {
        if (source == &shift)
            return available(!std::strcmp(signature, "ShiftStateDataValueChanged(ShiftStateDataValue*)"));
        return available(source == &view && !std::strcmp(signature, "appStateChanged(State)"));
    });
    assert(bound.visibility && !std::strcmp(bound.visibility, "appStateChanged(State)"));
    assert(!bound.permission && bound.shift &&
           !std::strcmp(bound.shift, "ShiftStateDataValueChanged(ShiftStateDataValue*)"));
    assert(bound.generic == SignalAttempt::Missing && bound.typed == SignalAttempt::Connected);

    // A failed window connection must not prevent a shift subscription.
    bound = watchLayout(&view, &shift, [&](QObject *source, const char *) {
        return available(source == &shift);
    });
    assert(!bound.visibility && !bound.permission && bound.shift);

    bound = watchLayout(&view, &shift, [](QObject *, const char *) { return SignalAttempt::Missing; });
    assert(!bound.visibility && !bound.permission && !bound.shift);
    assert(bound.shiftConnection() == SignalAttempt::Missing);

    for (auto fallback : {SignalAttempt::Missing, SignalAttempt::Rejected, SignalAttempt::Connected}) {
        bound = watchLayout(nullptr, &shift, [&](QObject *, const char *signature) {
            return !std::strcmp(signature, "valueChanged(DataValue*)") ? SignalAttempt::Rejected : fallback;
        });
        assert(bound.generic == SignalAttempt::Rejected && bound.typed == fallback);
        assert(bound.shiftConnection() == (fallback == SignalAttempt::Connected ?
                                           SignalAttempt::Connected : SignalAttempt::Rejected));
    }

    bound = watchLayout(&view, nullptr, [&](QObject *source, const char *) {
        assert(source == &view);
        return SignalAttempt::Connected;
    });
    assert(bound.visibility && bound.permission && !bound.shift);
    assert(bound.shiftConnection() == SignalAttempt::Skipped);
}

class Model : public QAbstractListModel {
public:
    int rowCount(const QModelIndex &) const override { return 0; }
    QVariant data(const QModelIndex &, int) const override { return {}; }
    bool submit() override { ++called; return accepted; }
    void revert() override { assert(false); }
    unsigned called = 0;
    bool accepted = false;
};

int main() {
    shiftSourceChecks();
    layoutSubscriptions();
    Model model;
    assert(readBool(&model, "submit()", "missing") == false);
    model.accepted = true;
    assert(readBool(&model, "submit()", "missing") == true && model.called == 2);
    assert(!readBool(&model, "revert()", "missing"));
    assert(!readBool(nullptr, "submit()", "missing"));
    QTimer timer;
    assert(readBool(&timer, "unknown()", "singleShot") == false);
    timer.setSingleShot(true);
    assert(readBool(&timer, "unknown()", "singleShot") == true);
    assert(!readBool(&timer, "timeout()", "interval"));
    assert(!readBool(&timer, "voiceCardsVisible()", "voiceCardsVisible"));
    timer.setProperty("voiceCardsVisible", true);
    assert(!readBool(&timer, "voiceCardsVisible()", "voiceCardsVisible"));
    model.moveToThread(nullptr);
    assert(!readBool(&model, "submit()", "missing") && model.called == 2);
}
