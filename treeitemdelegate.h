#pragma once

#include <QStyledItemDelegate>

// Custom data roles carried by tree items. `Qt::UserRole` is the item ID and
// `Qt::UserRole + 2` the searchable text (see MainWindow::_addTreeItem).
namespace TreeRole {
    enum {
        Status = Qt::UserRole + 10, // QString: Idle, OnDisk, Confirmed, Garbage, Condemned
        Title,                      // QString: one-line title. Absent on parent rows.
        Tag,                        // QString: "E02" for episodes, kind for film extras
        Format,                     // QString: the format this row's own file is, e.g. "Blu-ray"
        ShowFormats,                // bool: draw the DVD / BD / 4K badge strip
        Note,                       // QString: transient annotation, e.g. match results
        Group,                      // QString: rows with the same group under a parent are editions of one thing
        Primary,                    // QString: on a hidden edition row, the ID of the row that stands for the group
        Editions,                   // QVariantList of {format, id, status} maps, on the visible (primary) row
        Category,                   // QString: "Films" / "TvShows" on the two root rows of the identified tree
        Runtime,                    // int: playing time in seconds; absent / 0 = unknown
        ActiveId,                   // QString: edition the user picked by clicking a badge; empty = automatic
        Year,                       // QString: a film's release year, for the sub-line
        Folded,                     // bool: a film whose only visible video is its feature presentation; the film row stands for that video
    };

    // For a folded film, the (hidden) feature presentation row it stands for; otherwise `index`.
    QModelIndex effective(const QModelIndex &index);
    // The edition a merged row currently stands for: {format, id, status}. Empty
    // for rows that aren't merged groups.
    QVariantMap resolvedEdition(const QModelIndex &index);
    // ID / status of whatever the row targets: its active edition, or itself.
    QString itemId(const QModelIndex &index);
    QString itemStatus(const QModelIndex &index);
    bool statusHasFile(const QString &status);
}

// Paints leaf rows as a large single-line title with a sub-line of details:
// the episode tag on the left and DVD / BD / 4K badges on the right. Clicking
// a badge picks which edition the row targets.
class TreeItemDelegate : public QStyledItemDelegate {
public:
    // `dimIdle` fades rows with no file on disk (shows and films); the disks
    // tree has no such concept.
    explicit TreeItemDelegate(bool dimIdle, QObject *parent = nullptr);

    void paint(QPainter *painter, const QStyleOptionViewItem &option, const QModelIndex &index) const override;
    QSize sizeHint(const QStyleOptionViewItem &option, const QModelIndex &index) const override;
    bool editorEvent(QEvent *event, QAbstractItemModel *model, const QStyleOptionViewItem &option, const QModelIndex &index) override;

private:
    bool _dimIdle;
};
