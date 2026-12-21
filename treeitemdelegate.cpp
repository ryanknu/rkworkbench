#include "treeitemdelegate.h"

#include <QApplication>
#include <QMouseEvent>
#include <QPainter>
#include <QTreeView>
#include <vector>

namespace TreeRole {

bool statusHasFile(const QString &status) {
    return status == "OnDisk" || status == "Confirmed";
}

QModelIndex effective(const QModelIndex &index) {
    if (!index.data(Folded).toBool()) return index;
    const QAbstractItemModel *model = index.model();
    for (int i = 0; i < model->rowCount(index); ++i) {
        const QModelIndex child = model->index(i, 0, index);
        if (child.data(Primary).toString().isEmpty()) return child;
    }
    return index;
}

QVariantMap resolvedEdition(const QModelIndex &rawIndex) {
    const QModelIndex index = effective(rawIndex);
    const QVariantList list = index.data(Editions).toList();
    if (list.isEmpty()) return {};
    const QString active = index.data(ActiveId).toString();
    for (const QVariant &e : list) {
        if (e.toMap()["id"].toString() == active) return e.toMap();
    }
    for (const QVariant &e : list) {
        if (statusHasFile(e.toMap()["status"].toString())) return e.toMap();
    }
    return list.first().toMap();
}

QString itemId(const QModelIndex &rawIndex) {
    const QModelIndex index = effective(rawIndex);
    const QVariantMap e = resolvedEdition(index);
    return e.isEmpty() ? index.data(Qt::UserRole).toString() : e["id"].toString();
}

QString itemStatus(const QModelIndex &rawIndex) {
    const QModelIndex index = effective(rawIndex);
    const QVariantMap e = resolvedEdition(index);
    return e.isEmpty() ? index.data(Status).toString() : e["status"].toString();
}

}

namespace {

const QColor kPresent(46, 160, 67);   // badge / checkmark: file present
const QColor kGarbage(0, 188, 212);   // Files tree: safe to collect
const QColor kCondemned(220, 60, 60); // Files tree: .d leftover

struct BadgeDef { const char *label; const char *format; };
const BadgeDef kBadges[] = { {"DVD", "DVD"}, {"BD", "Blu-ray"}, {"4K", "4K"} };

struct Badge { QRect rect; BadgeDef def; };

QFont scaled(const QFont &base, double factor, bool bold = false) {
    QFont f(base);
    f.setPointSizeF(base.pointSizeF() * factor);
    f.setBold(bold);
    return f;
}

QRect contentRect(const QRect &rect) { return rect.adjusted(4, 3, -8, -3); }

int titleHeight(const QFont &base) { return QFontMetrics(scaled(base, 1.25)).height(); }

// Badges are right-aligned on the sub-line.
std::vector<Badge> layoutBadges(const QStyleOptionViewItem &option) {
    const QRect r = contentRect(option.rect);
    const QFontMetrics sfm(scaled(option.font, 0.85));
    const int y = r.top() + titleHeight(option.font) + 2;
    std::vector<Badge> badges;
    int right = r.right();
    for (int i = std::size(kBadges) - 1; i >= 0; --i) {
        const int w = sfm.horizontalAdvance(kBadges[i].label) + 12;
        badges.insert(badges.begin(), { QRect(right - w + 1, y, w, sfm.height()), kBadges[i] });
        right -= w + 5;
    }
    return badges;
}

QVariantMap editionFor(const QModelIndex &index, const QString &format) {
    for (const QVariant &e : index.data(TreeRole::Editions).toList()) {
        if (e.toMap()["format"].toString() == format) return e.toMap();
    }
    return {};
}

}

TreeItemDelegate::TreeItemDelegate(bool dimIdle, QObject *parent)
    : QStyledItemDelegate(parent), _dimIdle(dimIdle) {}

QSize TreeItemDelegate::sizeHint(const QStyleOptionViewItem &option, const QModelIndex &rawIndex) const {
    const QModelIndex index = TreeRole::effective(rawIndex);
    QSize base = QStyledItemDelegate::sizeHint(option, rawIndex);
    if (!index.data(TreeRole::Title).isValid()) {
        // Parent row (a show, film or disk).
        return QSize(base.width(), QFontMetrics(scaled(option.font, 1.15, true)).height() + 10);
    }
    int h = titleHeight(option.font) + 10;
    if (!index.data(TreeRole::Tag).toString().isEmpty()
        || index.data(TreeRole::ShowFormats).toBool()
        || !index.data(TreeRole::Year).toString().isEmpty()
        || !index.data(TreeRole::Note).toString().isEmpty()) {
        h += QFontMetrics(scaled(option.font, 0.85)).height() + 2;
    }
    return QSize(base.width(), h);
}

bool TreeItemDelegate::editorEvent(QEvent *event, QAbstractItemModel *model, const QStyleOptionViewItem &option, const QModelIndex &rawIndex) {
    const QModelIndex index = TreeRole::effective(rawIndex);
    if (event->type() == QEvent::MouseButtonRelease && index.data(TreeRole::ShowFormats).toBool()) {
        auto *me = static_cast<QMouseEvent *>(event);
        if (me->button() == Qt::LeftButton) {
            for (const Badge &b : layoutBadges(option)) {
                if (!b.rect.contains(me->pos())) continue;
                const QVariantMap e = editionFor(index, b.def.format);
                if (e.isEmpty()) break;
                model->setData(index, e["id"], TreeRole::ActiveId);
                // Selection handlers key off the row's target, so re-fire them.
                if (auto *view = qobject_cast<QTreeView *>(const_cast<QWidget *>(option.widget))) {
                    view->selectionModel()->clearSelection();
                    view->setCurrentIndex(rawIndex);
                }
                return true;
            }
        }
    }
    return QStyledItemDelegate::editorEvent(event, model, option, rawIndex);
}

void TreeItemDelegate::paint(QPainter *painter, const QStyleOptionViewItem &option, const QModelIndex &rawIndex) const {
    // A folded film paints as the feature presentation it stands for, under the film's name.
    const bool folded = rawIndex.data(TreeRole::Folded).toBool();
    const QModelIndex index = TreeRole::effective(rawIndex);
    QStyleOptionViewItem opt(option);
    initStyleOption(&opt, rawIndex);
    const bool selected = opt.state & QStyle::State_Selected;
    const QPalette &pal = opt.palette;
    const QColor textColor = pal.color(selected ? QPalette::HighlightedText : QPalette::Text);

    // Background, selection and hover, without any text of its own.
    QString displayText = opt.text;
    opt.text.clear();
    QStyle *style = opt.widget ? opt.widget->style() : QApplication::style();
    style->drawControl(QStyle::CE_ItemViewItem, &opt, painter, opt.widget);

    painter->save();
    painter->setRenderHint(QPainter::Antialiasing);
    const QRect r = contentRect(opt.rect);

    if (!index.data(TreeRole::Title).isValid()) {
        painter->setFont(scaled(opt.font, 1.15, true));
        painter->setPen(textColor);
        QString text = QFontMetrics(painter->font()).elidedText(displayText, Qt::ElideRight, r.width());
        painter->drawText(r, Qt::AlignVCenter | Qt::AlignLeft, text);
        painter->restore();
        return;
    }

    const QVariantList editions = index.data(TreeRole::Editions).toList();
    const QVariantMap active = TreeRole::resolvedEdition(index);
    const QString status = TreeRole::itemStatus(index);
    const QString title = folded ? displayText : index.data(TreeRole::Title).toString();
    const QString tag = index.data(TreeRole::Tag).toString();
    const QString note = index.data(TreeRole::Note).toString();
    const bool showFormats = index.data(TreeRole::ShowFormats).toBool();

    bool hasFile = TreeRole::statusHasFile(status);
    int presentCount = 0;
    for (const QVariant &e : editions) {
        if (TreeRole::statusHasFile(e.toMap()["status"].toString())) { hasFile = true; ++presentCount; }
    }

    // Line 1: [title ......................] [size] [check]
    QColor titleColor = textColor;
    if (!selected) {
        if (status == "Garbage") titleColor = kGarbage;
        else if (status == "Condemned") titleColor = kCondemned;
    }
    if (_dimIdle && !hasFile) titleColor.setAlpha(140);

    const QFont titleFont = scaled(opt.font, 1.25);
    const QFontMetrics tfm(titleFont);
    int right = r.right();

    if (status == "Confirmed") {
        painter->setFont(scaled(opt.font, 1.25, true));
        painter->setPen(selected ? textColor : kPresent);
        const int w = QFontMetrics(painter->font()).horizontalAdvance(QStringLiteral("✓"));
        painter->drawText(QRect(right - w, r.top(), w, tfm.height()), Qt::AlignVCenter | Qt::AlignRight, QStringLiteral("✓"));
        right -= w + 8;
    }
    const int runtimeSecs = index.data(TreeRole::Runtime).toInt();
    if (runtimeSecs > 0 && !showFormats) {
        // Right-aligned, so odd lengths (extras, double episodes) stand out at a glance.
        const QString rt = QStringLiteral("%1:%2:%3").arg(runtimeSecs / 3600)
            .arg(runtimeSecs / 60 % 60, 2, 10, QChar('0')).arg(runtimeSecs % 60, 2, 10, QChar('0'));
        const QFont rtFont = scaled(opt.font, 1.0, true);
        painter->setFont(rtFont);
        QColor c = textColor;
        c.setAlpha(200);
        painter->setPen(c);
        const int w = QFontMetrics(rtFont).horizontalAdvance(rt);
        painter->drawText(QRect(right - w, r.top(), w, tfm.height()), Qt::AlignVCenter | Qt::AlignRight, rt);
        right -= w + 10;
    }
    painter->setFont(titleFont);
    painter->setPen(titleColor);
    painter->drawText(QRect(r.left(), r.top(), right - r.left(), tfm.height()), Qt::AlignVCenter | Qt::AlignLeft,
                      tfm.elidedText(title, Qt::ElideRight, right - r.left()));

    // Line 2: [S01E02] [note] ............................ [DVD] [BD] [4K]
    const QFont subFont = scaled(opt.font, 0.85);
    const QFontMetrics sfm(subFont);
    const int y = r.top() + tfm.height() + 2;
    int x = r.left();
    int textRight = r.right();
    painter->setFont(subFont);

    if (showFormats) {
        const auto badges = layoutBadges(opt);
        textRight = badges.front().rect.left() - 8;
        for (const Badge &b : badges) {
            const QVariantMap e = editionFor(index, b.def.format);
            const bool present = !e.isEmpty() && TreeRole::statusHasFile(e["status"].toString());
            const bool isActive = !e.isEmpty() && e["id"] == active["id"];
            const QRectF pill(b.rect);
            if (present) {
                painter->setPen(Qt::NoPen);
                painter->setBrush(kPresent);
                painter->drawRoundedRect(pill, 4, 4);
                painter->setPen(Qt::white);
            } else {
                QColor c = textColor; c.setAlpha(80);
                painter->setPen(QPen(c, 1));
                painter->setBrush(Qt::NoBrush);
                painter->drawRoundedRect(pill.adjusted(0.5, 0.5, -0.5, -0.5), 4, 4);
            }
            painter->drawText(pill, Qt::AlignCenter, b.def.label);
            if (isActive && (presentCount > 1 || !present)) {
                // Marks the row's target when it isn't obvious: several files, or an empty slot.
                painter->setPen(QPen(textColor, 1.5));
                painter->setBrush(Qt::NoBrush);
                painter->drawRoundedRect(pill.adjusted(-2, -2, 2, 2), 5, 5);
            }
            painter->setFont(subFont);
        }
    }
    // "S01E02 · 45m" for episodes, "2007 · 1h 52m" for films; gives way to the badges.
    QStringList details;
    if (!tag.isEmpty()) details << tag;
    const QString year = index.data(TreeRole::Year).toString();
    if (!year.isEmpty()) details << year;
    if (runtimeSecs > 0 && showFormats) {
        const int mins = (runtimeSecs + 30) / 60;
        details << (mins >= 60 ? QStringLiteral("%1h %2m").arg(mins / 60).arg(mins % 60) : QStringLiteral("%1m").arg(mins));
    }
    if (!details.isEmpty()) {
        QColor c = textColor; c.setAlpha(190);
        painter->setPen(c);
        const int avail = textRight - x;
        if (avail > 0) {
            const QString detail = sfm.elidedText(details.join(QStringLiteral(" · ")), Qt::ElideRight, avail);
            const int w = sfm.horizontalAdvance(detail);
            painter->drawText(QRect(x, y, w, sfm.height()), Qt::AlignVCenter | Qt::AlignLeft, detail);
            x += w + 10;
        }
    }
    if (!note.isEmpty()) {
        QColor c = textColor; c.setAlpha(170);
        painter->setPen(c);
        const int avail = textRight - x;
        if (avail > 0) {
            painter->drawText(QRect(x, y, avail, sfm.height()), Qt::AlignVCenter | Qt::AlignLeft,
                              sfm.elidedText(note, Qt::ElideRight, avail));
        }
    }

    painter->restore();
}
