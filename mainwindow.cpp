#include "mainwindow.h"
#include "./ui_mainwindow.h"
#include "settingsdialog.h"
#include "treeitemdelegate.h"
#include <QDebug>
#include <QMenu>
#include <QAction>
#include <QAudioOutput>
#include <QFileInfo>
#include <QVideoSink>
#include <QProcess>
#include <QDialog>
#include <QLineEdit>
#include <QCheckBox>
#include <QFormLayout>
#include <QDialogButtonBox>
#include <QFileDialog>
#include <QMessageBox>
#include <QPixmap>
#include <QSettings>
#include <QShortcut>
#include <QHeaderView>
#include <QVBoxLayout>
#include <QHBoxLayout>
#include <QLabel>
#include <QPushButton>
#include <QTableWidget>
#include <QDateTime>
#include <fstream>
#include <string>
#include <set>
#include <format>
#include <optional>
#include <unordered_map>
#include <algorithm>
#include <cmath>
#include <memory>
#include <QMouseEvent>
#include <QMediaMetaData>
#include <QMediaFormat>
#include <QNetworkRequest>
#include <QNetworkReply>
#include <QDir>
#include <nlohmann/json.hpp>

namespace fs = std::filesystem;
using json = nlohmann::json;

QString q(const std::string& str)
{
    return QString::fromStdString(str);
}

// Formats a player position, in milliseconds, as "HH:MM:SS.mmm".
static QString _formatPositionMs(qint64 ms) {
    if (ms < 0) ms = 0;
    qint64 hours = ms / 3600000;
    qint64 minutes = (ms / 60000) % 60;
    qint64 seconds = (ms / 1000) % 60;
    qint64 millis = ms % 1000;
    return q(std::format("{:02}:{:02}:{:02}.{:03}", hours, minutes, seconds, millis));
}

// Parses a user-entered position string into a millisecond count. Accepts
// "HH:MM:SS.mmm" as well as shorter forms with the leading components
// omitted ("MM:SS", "SS.mmm", ...) and a bare millisecond count. Returns
// nullopt if the text isn't a plausible position.
static std::optional<qint64> _parsePositionMs(const QString& text) {
    QString s = text.trimmed();
    if (s.isEmpty()) return std::nullopt;
    if (!s.contains(':')) {
        // Bare number: treat as milliseconds, for backwards compatibility
        // with what this field used to display/accept.
        bool ok = false;
        qint64 ms = s.toLongLong(&ok);
        if (!ok || ms < 0) return std::nullopt;
        return ms;
    }
    QStringList parts = s.split(':');
    if (parts.isEmpty() || parts.size() > 3) return std::nullopt;
    while (parts.size() < 3) parts.prepend("0");
    bool ok1 = false, ok2 = false, ok3 = false;
    qint64 hours = parts[0].toLongLong(&ok1);
    qint64 minutes = parts[1].toLongLong(&ok2);
    double seconds = parts[2].toDouble(&ok3);
    if (!ok1 || !ok2 || !ok3) return std::nullopt;
    if (hours < 0 || minutes < 0 || minutes >= 60 || seconds < 0 || seconds >= 60) return std::nullopt;
    return hours * 3600000 + minutes * 60000 + (qint64)std::llround(seconds * 1000.0);
}

void setMouseTrackingRecursive(QWidget *parent, bool enable) {
    if (!parent) return;

    // Set for the parent widget
    parent->setMouseTracking(enable);

    // Recursively set for all children
    QList<QWidget *> children = parent->findChildren<QWidget *>();
    for (QWidget *child : children) {
        child->setMouseTracking(enable);
    }
}

// The identified tree is two root rows, Films and TV Shows, with everything else beneath them.
// Rows are therefore: category (depth 0), show / film (1), episode / video (2).
static bool isCategory(const QModelIndex &i) { return i.isValid() && !i.parent().isValid(); }
static bool isLeaf(const QModelIndex &i) { return i.isValid() && i.parent().isValid() && i.parent().parent().isValid(); }
static bool isFolded(const QModelIndex &i) { return i.isValid() && i.data(TreeRole::Folded).toBool(); }
static bool isTvIndex(QModelIndex i) {
    while (i.parent().isValid()) i = i.parent();
    return i.data(TreeRole::Category).toString() == "TvShows";
}

static QString humanSize(quint64 bytes) {
    const char *units[] = {"B", "KiB", "MiB", "GiB", "TiB"};
    double v = double(bytes);
    int u = 0;
    while (v >= 1024.0 && u < 4) { v /= 1024.0; ++u; }
    return u == 0 ? QString("%1 B").arg(bytes) : QString("%1 %2").arg(v, 0, 'f', 2).arg(units[u]);
}

void MainWindow::_updateInventorySummary() {
    if (!_inventoryTable || !_inventorySummary || !_inventoryDialog) return;
    quint64 total = 0, collectable = 0;
    int collectableCount = 0;
    for (int r = 0; r < _inventoryTable->rowCount(); ++r) {
        auto *sizeItem = _inventoryTable->item(r, 1);
        quint64 size = sizeItem->data(Qt::UserRole + 1).toULongLong();
        total += size;
        if (sizeItem->data(Qt::UserRole + 2).toBool()) { collectable += size; ++collectableCount; }
    }
    if (auto *btn = _inventoryDialog->findChild<QPushButton *>("collectGarbageBtn")) {
        btn->setEnabled(collectableCount > 0);
        btn->setText(QString("Collect Garbage (%1)").arg(humanSize(collectable)));
    }
    _inventorySummary->setText(QString("%1 files, %2 total. Garbage collection would remove %3 of them (%4).")
        .arg(_inventoryTable->rowCount()).arg(humanSize(total)).arg(collectableCount).arg(humanSize(collectable)));
}

// A flat list of every file under the media directory: what garbage collection would remove
// first, then everything else, each by size descending, so redundant copies stand out.
void MainWindow::_showFileInventory(const nlohmann::json &entries) {
    if (!_inventoryDialog) {
        auto *dlg = new QDialog(this);
        dlg->setAttribute(Qt::WA_DeleteOnClose);
        dlg->setWindowTitle("File Inventory");
        dlg->resize(960, 600);
        _inventoryDialog = dlg;

        auto *layout = new QVBoxLayout(dlg);
        _inventorySummary = new QLabel(dlg);
        layout->addWidget(_inventorySummary);

        auto *table = new QTableWidget(0, 3, dlg);
        _inventoryTable = table;
        table->setHorizontalHeaderLabels({ "Garbage", "Size", "File" });
        table->setSelectionBehavior(QAbstractItemView::SelectRows);
        table->setSelectionMode(QAbstractItemView::ExtendedSelection);
        table->setEditTriggers(QAbstractItemView::NoEditTriggers);
        table->setAlternatingRowColors(true);
        table->setShowGrid(false);
        table->verticalHeader()->hide();
        table->horizontalHeader()->setSectionResizeMode(0, QHeaderView::ResizeToContents);
        table->horizontalHeader()->setSectionResizeMode(1, QHeaderView::ResizeToContents);
        table->horizontalHeader()->setSectionResizeMode(2, QHeaderView::Stretch);
        layout->addWidget(table);

        auto *buttons = new QHBoxLayout();
        auto *deleteBtn = new QPushButton("Delete Selected...", dlg);
        deleteBtn->setEnabled(false);
        auto *collectBtn = new QPushButton("Collect Garbage", dlg);
        collectBtn->setObjectName("collectGarbageBtn");
        collectBtn->setEnabled(false);
        auto *closeBtn = new QPushButton("Close", dlg);
        buttons->addWidget(deleteBtn);
        buttons->addWidget(collectBtn);
        buttons->addStretch();
        buttons->addWidget(closeBtn);
        layout->addLayout(buttons);

        connect(closeBtn, &QPushButton::clicked, dlg, &QDialog::close);
        connect(collectBtn, &QPushButton::clicked, dlg, [this]() {
            collect_garbage();
            file_inventory(); // queued after the collection, so the list refreshes
        });
        connect(table, &QTableWidget::itemSelectionChanged, dlg, [table, deleteBtn]() {
            deleteBtn->setEnabled(!table->selectionModel()->selectedRows().isEmpty());
        });

        auto deleteSelected = [this, table, dlg]() {
            auto rows = table->selectionModel()->selectedRows();
            if (rows.isEmpty()) return;
            quint64 total = 0;
            QStringList paths;
            std::vector<std::string> ids;
            for (const auto &r : rows) {
                total += table->item(r.row(), 1)->data(Qt::UserRole + 1).toULongLong();
                paths << table->item(r.row(), 2)->text();
                ids.push_back(table->item(r.row(), 2)->data(Qt::UserRole).toString().toStdString());
            }
            QMessageBox box(QMessageBox::Warning, "Delete files",
                QString("Permanently delete %1 file(s), %2? This can't be undone.").arg(rows.size()).arg(humanSize(total)),
                QMessageBox::Yes | QMessageBox::No, dlg);
            box.setDefaultButton(QMessageBox::No);
            box.setDetailedText(paths.join("\n"));
            if (box.exec() != QMessageBox::Yes) return;
            for (const auto &id : ids) delete_inventory_file(id.c_str());
        };
        connect(deleteBtn, &QPushButton::clicked, dlg, deleteSelected);
        auto *deleteKey = new QShortcut(QKeySequence::Delete, table);
        deleteKey->setContext(Qt::WidgetShortcut);
        connect(deleteKey, &QShortcut::activated, dlg, deleteSelected);
    }

    auto *table = _inventoryTable;
    table->setRowCount(0);
    for (const auto &entry : entries) {
        int row = table->rowCount();
        table->insertRow(row);
        bool collectable = entry["collectable"].get<bool>();
        quint64 size = entry["size"].get<std::uint64_t>();

        auto *gc = new QTableWidgetItem(collectable ? "Yes" : "");
        auto *sizeItem = new QTableWidgetItem(humanSize(size));
        sizeItem->setTextAlignment(Qt::AlignRight | Qt::AlignVCenter);
        sizeItem->setData(Qt::UserRole + 1, QVariant::fromValue(size));
        sizeItem->setData(Qt::UserRole + 2, collectable);
        auto *path = new QTableWidgetItem(q(entry["path"].get<std::string>()));
        path->setData(Qt::UserRole, q(entry["id"].get<std::string>()));
        if (collectable) {
            for (auto *item : { gc, sizeItem, path }) item->setForeground(QColor(220, 60, 60));
        }
        table->setItem(row, 0, gc);
        table->setItem(row, 1, sizeItem);
        table->setItem(row, 2, path);
    }
    _updateInventorySummary();
    _inventoryDialog->show();
    _inventoryDialog->raise();
    _inventoryDialog->activateWindow();
}

void MainWindow::_resetIdentifiedRoots() {
    auto* model = dynamic_cast<QStandardItemModel *>(ui->identifiedTree->model());
    model->removeRows(0, model->rowCount());
    for (auto [label, key] : { std::pair{"Films", "Films"}, std::pair{"TV Shows", "TvShows"} }) {
        auto root = new QStandardItem(label);
        root->setData(key, TreeRole::Category);
        root->setSelectable(false);
        model->invisibleRootItem()->appendRow(root);
    }
    ui->identifiedTree->expandAll();
}

void MainWindow::_addTreeItem(std::string treeName, std::string id, std::string parentId, std::string parentText, const nlohmann::json &item) {
    auto tree = treeName == "Files" ? ui->disksTree : ui->identifiedTree;

    // Find or create parent
    auto* model = dynamic_cast<QStandardItemModel *>(tree->model());
    QStandardItem* container = model->invisibleRootItem();
    if (treeName != "Files") container = model->item(treeName == "Films" ? 0 : 1);
    QList<QStandardItem*> items;
    for (int i = 0; i < container->rowCount(); ++i) {
        if (container->child(i)->text() == q(parentText)) items.append(container->child(i));
    }
    QStandardItem* parent;
    bool newParent = items.empty();
    if (items.empty()) {
        parent = new QStandardItem(parentText.data());
        parent->setSelectable(true);
        if (!parentId.empty()) {
            parent->setData(q(parentId.data()), Qt::UserRole);
        }
        container->appendRow(parent);
    } else {
        parent = items.at(0);
        if (!parentId.empty() && parent->data(Qt::UserRole).toString().isEmpty()) {
             parent->setData(q(parentId.data()), Qt::UserRole);
             parent->setSelectable(true);
        }
    }

    // Make item
    auto optString = [&](const char *key) {
        return item[key].is_null() ? QString() : q(item[key].get<std::string>());
    };
    QString title = q(item["title"].get<std::string>());
    QString tag = optString("tag");
    // Plain text doubles as the searchable/accessible form of the row.
    QString text = tag.isEmpty() ? title : tag + " " + title;

    auto row = new QStandardItem(text);
    row->setData(q(id.data()), Qt::UserRole);
    row->setData(text, Qt::UserRole + 2);
    row->setData(title, TreeRole::Title);
    row->setData(tag, TreeRole::Tag);
    row->setData(optString("format"), TreeRole::Format);
    row->setData(item["show_formats"].get<bool>(), TreeRole::ShowFormats);
    row->setData(q(item["status"].get<std::string>()), TreeRole::Status);
    if (item.contains("runtime_secs") && item["runtime_secs"].is_number()) {
        row->setData(item["runtime_secs"].get<int>(), TreeRole::Runtime);
    }
    row->setData(optString("year"), TreeRole::Year);

    // Editions of one thing (a film's DVD / BD / 4K, an episode's) share a group and show as
    // a single line: the first to arrive is visible, later ones stay in the model, hidden.
    QString group = optString("group");
    QVariantMap entry{ {"format", optString("format")}, {"id", q(id)}, {"status", row->data(TreeRole::Status)} };
    QStandardItem *primary = nullptr;
    if (!group.isEmpty()) {
        row->setData(group, TreeRole::Group);
        for (int i = 0; i < parent->rowCount(); ++i) {
            auto child = parent->child(i);
            if (child->data(TreeRole::Group).toString() == group && child->data(TreeRole::Editions).isValid()) {
                primary = child;
                break;
            }
        }
    }
    if (primary) {
        auto list = primary->data(TreeRole::Editions).toList();
        list.append(entry);
        primary->setData(list, TreeRole::Editions);
        row->setData(primary->data(Qt::UserRole), TreeRole::Primary);
        parent->appendRow(row);
        tree->setRowHidden(row->row(), model->indexFromItem(parent), true);
    } else {
        if (!group.isEmpty()) row->setData(QVariantList{ entry }, TreeRole::Editions);
        parent->appendRow(row);
    }
    if (treeName == "Films") _refreshFilmFold(tree, model, parent);
    // Only a newly created parent opens; ones the user collapsed stay as they are.
    if (newParent) tree->setExpanded(model->indexFromItem(parent), true);
}

// A film whose only visible video is its feature presentation (no extras) is shown as a
// single row under Films, named for the film. The video row stays in the model, hidden,
// so nothing about the data or the files changes.
void MainWindow::_refreshFilmFold(QTreeView *tree, QStandardItemModel *model, QStandardItem *film) {
    if (!film || !film->parent() || film->parent()->parent()) return; // films only
    if (film->parent()->data(TreeRole::Category).toString() != "Films") return;
    QStandardItem *only = nullptr;
    int visible = 0;
    for (int i = 0; i < film->rowCount(); ++i) {
        auto child = film->child(i);
        if (!child->data(TreeRole::Primary).toString().isEmpty()) continue;
        ++visible;
        only = child;
    }
    bool fold = visible == 1 && !only->data(TreeRole::Group).toString().isEmpty();
    film->setData(fold, TreeRole::Folded);
    auto filmIndex = model->indexFromItem(film);
    for (int i = 0; i < film->rowCount(); ++i) {
        auto child = film->child(i);
        if (!child->data(TreeRole::Primary).toString().isEmpty()) continue;
        tree->setRowHidden(i, filmIndex, fold);
    }
}

void MainWindow::_removeTreeItemById(std::string treeName, std::string id) {
    auto tree = treeName == "Files" ? ui->disksTree : ui->identifiedTree;

    auto* model = dynamic_cast<QStandardItemModel *>(tree->model());
    auto items = model->match(model->index(0, 0), Qt::UserRole, q(id), 1, Qt::MatchExactly | Qt::MatchRecursive);

    if (!items.empty() && items.at(0).isValid()) {
        auto item = model->itemFromIndex(items.at(0));
        auto* parentItem = item->parent();
        if (!parentItem) {
            model->removeRow(item->row());
            return;
        }
        _detachEdition(tree, model, item);
        parentItem->removeRow(item->row());
        if (treeName == "Films") _refreshFilmFold(tree, model, parentItem);
        // A show or film with nothing left goes too, but never the Films / TV Shows roots.
        if (parentItem->rowCount() == 0 && parentItem->parent()) {
            parentItem->parent()->removeRow(parentItem->row());
        }
    }
}

// Takes `item` out of its edition group ahead of its removal. If it is the visible row of
// the group, another edition is promoted to stand in for it.
void MainWindow::_detachEdition(QTreeView *tree, QStandardItemModel *model, QStandardItem *item) {
    auto id = item->data(Qt::UserRole).toString();
    auto withoutThis = [&](QVariantList list) {
        list.removeIf([&](const QVariant &e) { return e.toMap()["id"].toString() == id; });
        return list;
    };

    auto primaryId = item->data(TreeRole::Primary).toString();
    if (!primaryId.isEmpty()) {
        auto found = model->match(model->index(0, 0), Qt::UserRole, primaryId, 1, Qt::MatchExactly | Qt::MatchRecursive);
        if (!found.isEmpty()) {
            auto primary = model->itemFromIndex(found.first());
            primary->setData(withoutThis(primary->data(TreeRole::Editions).toList()), TreeRole::Editions);
            if (primary->data(TreeRole::ActiveId).toString() == id) primary->setData(QString(), TreeRole::ActiveId);
        }
        return;
    }

    auto remaining = withoutThis(item->data(TreeRole::Editions).toList());
    if (remaining.isEmpty()) return;
    auto promotedId = remaining.first().toMap()["id"].toString();
    auto found = model->match(model->index(0, 0), Qt::UserRole, promotedId, 1, Qt::MatchExactly | Qt::MatchRecursive);
    if (found.isEmpty()) return;
    auto promoted = model->itemFromIndex(found.first());
    promoted->setData(remaining, TreeRole::Editions);
    promoted->setData(QString(), TreeRole::Primary);
    tree->setRowHidden(promoted->row(), found.first().parent(), false);
    for (const QVariant &e : remaining) {
        auto others = model->match(model->index(0, 0), Qt::UserRole, e.toMap()["id"], 1, Qt::MatchExactly | Qt::MatchRecursive);
        if (!others.isEmpty() && e.toMap()["id"].toString() != promotedId) {
            model->itemFromIndex(others.first())->setData(promotedId, TreeRole::Primary);
        }
    }
}

void MainWindow::_updateTreeItem(std::string treeName, std::string id, std::string status) {
    auto tree = treeName == "Files" ? ui->disksTree : ui->identifiedTree;

    auto* model = dynamic_cast<QStandardItemModel *>(tree->model());
    auto items = model->match(model->index(0, 0), Qt::UserRole, q(id), 1, Qt::MatchExactly | Qt::MatchRecursive);

    if (!items.empty() && items.at(0).isValid()) {
        auto item = model->itemFromIndex(items.at(0));
        item->setData(q(status), TreeRole::Status);

        // Keep the group's visible row in step with its hidden editions.
        QStandardItem *primary = item;
        auto primaryId = item->data(TreeRole::Primary).toString();
        if (!primaryId.isEmpty()) {
            auto found = model->match(model->index(0, 0), Qt::UserRole, primaryId, 1, Qt::MatchExactly | Qt::MatchRecursive);
            primary = found.isEmpty() ? nullptr : model->itemFromIndex(found.first());
        }
        if (primary) {
            auto list = primary->data(TreeRole::Editions).toList();
            for (auto &e : list) {
                auto m = e.toMap();
                if (m["id"].toString() == q(id)) {
                    m["status"] = q(status);
                    e = m;
                }
            }
            if (!list.isEmpty()) primary->setData(list, TreeRole::Editions);
        }
    }
}

void MainWindow::_selectTreeItem(std::string treeName, std::string id) {
    auto tree = treeName == "Files" ? ui->disksTree : ui->identifiedTree;

    auto* model = dynamic_cast<QStandardItemModel *>(tree->model());
    auto items = model->match(model->index(0, 0), Qt::UserRole, q(id), 1, Qt::MatchExactly | Qt::MatchRecursive);

    if (!items.empty() && items.at(0).isValid()) {
        auto index = items.at(0);
        // A hidden edition can't be selected; select the row standing in for it, aimed at it.
        auto primaryId = index.data(TreeRole::Primary).toString();
        if (!primaryId.isEmpty()) {
            auto found = model->match(model->index(0, 0), Qt::UserRole, primaryId, 1, Qt::MatchExactly | Qt::MatchRecursive);
            if (!found.isEmpty()) {
                model->setData(found.first(), q(id), TreeRole::ActiveId);
                index = found.first();
            }
        }
        // A folded film's video is hidden; select the film row standing in for it.
        if (index.parent().isValid() && isFolded(index.parent())) index = index.parent();
        tree->selectionModel()->select(index, QItemSelectionModel::ClearAndSelect | QItemSelectionModel::Rows);
        tree->setCurrentIndex(index);
        tree->scrollTo(index);
        for (auto p = index.parent(); p.isValid(); p = p.parent()) {
            tree->setExpanded(p, true);
        }
    }
}

void MainWindow::_changeGarbageSize(std::uint64_t size) {
    double gb = static_cast<double>(size) / (1024.0 * 1024.0 * 1024.0);
    ui->fileInventoryBtn->setText(q(std::format("File\nInventory\n({:.1f}G garbage)", gb)));
}

void MainWindow::_clearTrees() {
    auto* disksModel = dynamic_cast<QStandardItemModel *>(ui->disksTree->model());
    disksModel->removeRows(0, disksModel->rowCount());
    _resetIdentifiedRoots();

    _clearMetadataPanel();
}

/**
 * Retrieves the ID of the selected item in the tree.
 * Assumes the ID is set as the UserRole data on item in the data model.
 */
std::string MainWindow::_getIdForSelectedItemInTree(QTreeView *&tree)
{
    QModelIndex index = tree->currentIndex();
    if (!index.isValid()) {
        return "";
    }
    return TreeRole::itemId(index).toStdString();
}

void MainWindow::setAppModel(AppModel *theModel, std::string mediaDir) {
    appModel = theModel;
    _mediaDir = mediaDir;

    // Spin up background thread (2)
    start_rust_processing(this, mediaDir.c_str(), callback_wrapper);

    // Initial population of UI from `theModel`.

    // Initialize tree models
    auto* disksModel = new QStandardItemModel(this);
    auto* showsModel = new QStandardItemModel(this);
    disksModel->setHorizontalHeaderLabels({ "Unidentified" });
    showsModel->setHorizontalHeaderLabels({ "Identified" });
    ui->disksTree->setModel(disksModel);
    ui->identifiedTree->setModel(showsModel);
    _resetIdentifiedRoots();
    ui->disksTree->setItemDelegate(new TreeItemDelegate(false, ui->disksTree));
    ui->identifiedTree->setItemDelegate(new TreeItemDelegate(true, ui->identifiedTree));

    connect(ui->stitchBtn, &QPushButton::clicked, this, [this]() {
        perform_stitch();
        this->ffmpegQueueCount++;
        this->_updateFfmpegStatus();
    });

    connect(ui->stitchList->model(), &QAbstractItemModel::rowsMoved, this, [this](const QModelIndex &, int start, int end, const QModelIndex &, int destination) {
        int from = start;
        int to = destination;
        if (to > from) to--; // Adjust for internal move
        reorder_stitch(from, to);
    });

    ui->stitchList->setContextMenuPolicy(Qt::CustomContextMenu);
    connect(ui->stitchList, &QWidget::customContextMenuRequested, [this](const QPoint &pos) {
        auto index = ui->stitchList->indexAt(pos);
        QMenu menu;
        if (index.isValid()) {
            auto removeAction = menu.addAction("Remove");
            connect(removeAction, &QAction::triggered, [index]() {
                remove_from_stitch(index.row());
            });
        }
        auto clearAction = menu.addAction("Clear All");
        connect(clearAction, &QAction::triggered, []() {
            clear_stitch();
        });
        menu.exec(ui->stitchList->viewport()->mapToGlobal(pos));
    });

    connect(ui->cutBtn, &QPushButton::clicked, this, [this]() {
        add_cut_point((quint64)player->position());
    });

    connect(ui->cutAssignBtn, &QPushButton::clicked, this, [this]() {
        auto row = ui->cutSegmentsTable->currentRow();
        if (row < 0) return;
        auto selected = ui->identifiedTree->currentIndex();
        if (!isLeaf(selected) && !(isFolded(selected) && !isTvIndex(selected))) return;
        auto isTv = isTvIndex(selected);
        auto to = _getIdForSelectedItemInTree(ui->identifiedTree);
        if (to.empty()) return;
        assign_cut_segment((size_t)row, to.c_str(), isTv);
    });

    connect(ui->cutProcessBtn, &QPushButton::clicked, this, [this]() {
        auto command = _encodeCommand.toStdString();
        process_cuts(command.c_str());
        this->ffmpegQueueCount++;
        this->_updateFfmpegStatus();
    });

    connect(ui->cutCancelBtn, &QPushButton::clicked, this, [this]() {
        cancel_cut();
    });

    ui->cutSegmentsTable->setContextMenuPolicy(Qt::CustomContextMenu);
    connect(ui->cutSegmentsTable, &QWidget::customContextMenuRequested, this, [this](const QPoint &pos) {
        auto row = ui->cutSegmentsTable->rowAt(pos.y());
        QMenu menu;
        if (row >= 0) {
            auto unassignAction = menu.addAction(q("Unassign"));
            connect(unassignAction, &QAction::triggered, [row]() { unassign_cut_segment((size_t)row); });
            auto removeAction = menu.addAction(q("Remove Cut Point Before This Segment"));
            removeAction->setEnabled(row > 0);
            connect(removeAction, &QAction::triggered, [row]() { remove_cut_point((size_t)(row - 1)); });
        }
        menu.exec(ui->cutSegmentsTable->viewport()->mapToGlobal(pos));
    });

    ui->disksTree->setRootIsDecorated(false);
    ui->disksTree->setItemsExpandable(false);

    auto handleTsSeek = [&](const QModelIndex &index) {
        // _mRequestedPlayerPosition is intentionally left alone here: it
        // already holds wherever the player last landed (either from the
        // previous title's auto-seek or a manual seek), so leaving it
        // untouched is what carries the playback position forward across
        // title switches (many shows have consistent title cards at a
        // non-zero offset, which makes this useful for identification). A
        // match-scan "ts=" marker below overrides it for this title only.
        if (!index.isValid()) return;
        auto text = index.data(Qt::DisplayRole).toString().toStdString();
        size_t tsPos = text.find("ts=");
        if (tsPos != std::string::npos) {
            size_t endPos = text.find("]", tsPos);
            if (endPos == std::string::npos) endPos = text.length();
            std::string tsStr = text.substr(tsPos + 3, endPos - (tsPos + 3));
            try {
                _mRequestedPlayerPosition = std::stoll(tsStr);
            } catch (...) {}
        }
    };

    // When selecting an entry on the disks tree, load item in player.
    connect(ui->disksTree->selectionModel(), &QItemSelectionModel::selectionChanged, [this, handleTsSeek](const QItemSelection &selected, const QItemSelection &) {
        if (_mCutModeActive) cancel_cut();
        if (!selected.indexes().isEmpty()) {
            auto index = selected.indexes().first();
            handleTsSeek(index);
            _mSeekPending = true;
            auto titleId = index.data(Qt::UserRole).toString().toStdString();
            auto fileName = get_filename_for_title_id(titleId.c_str());
            if (!fileName) return;
            std::string path(fileName);
            free_string(fileName);

            _clearMetadataPanel();
            fetch_mkv_info(path.c_str());
            ui->metadataTitle->setText(QFileInfo(q(path)).fileName());
            _setFileInfo(q(path), index.data(TreeRole::Format).toString());

            _loadInPlayer(q(path));
        } else {
            // Note: deliberately not resetting _mRequestedPlayerPosition
            // here. Qt can emit an intermediate selectionChanged with an
            // empty `selected` set while transitioning between rows (a
            // "deselect old" step ahead of "select new"), and zeroing here
            // would wipe out the carried-over position before the real
            // selection lands.
            _mSeekPending = true;
        }
    });

    // Selecting an identified item loads its file (if any) and metadata. Episodes and film
    // videos need different lookups, so the kind comes from the root the row sits under.
    connect(ui->identifiedTree->selectionModel(), &QItemSelectionModel::selectionChanged, [this, handleTsSeek](const QItemSelection &selected, const QItemSelection &) {
        if (!selected.indexes().isEmpty()) {
            auto index = selected.indexes().first();
            handleTsSeek(index);
            auto id = TreeRole::itemId(index).toStdString();
            bool isTv = isTvIndex(index);
            _clearMetadataPanel();
            if (!id.empty()) {
                fetch_tmdb_still(id.c_str(), isTv);
                auto fileName = isTv ? get_filename_for_tv_episode_id(id.c_str()) : get_filename_for_film_video_id(id.c_str());
                if (fileName) {
                    _mSeekPending = true;
                    fetch_mkv_info(fileName);
                    _setFileInfo(q(fileName), index.data(TreeRole::Format).toString());
                    _loadInPlayer(q(fileName));
                    free_string(fileName);
                } else {
                    player->setPosition(_mRequestedPlayerPosition);
                }
                bool portable = isTv ? has_portable_for_tv_episode(id.c_str()) : has_portable_for_film_video(id.c_str());
                if (portable) {
                    ui->metadataPortable->setText("Portable version: Yes");
                    ui->metadataPortable->setStyleSheet("color: green; font-weight: bold;");
                } else {
                    ui->metadataPortable->setText("Portable version: No");
                    ui->metadataPortable->setStyleSheet("");
                }
            }
        } else {
            // See the disksTree handler above for why we don't reset
            // _mRequestedPlayerPosition here.
            _mSeekPending = true;
            _clearMetadataPanel();
        }
    });

}

MainWindow::MainWindow(QWidget *parent)
    : QMainWindow(parent), ui(new Ui::MainWindow)
{
    ui->setupUi(this);
    ui->ffmpegStatusWidget->setMinimumHeight(30);
    ui->rsyncStatusWidget->setMinimumHeight(30);
    ui->copyStatusWidget->setMinimumHeight(30);
    ui->stitchGroup->hide();
    ui->cutBtn->hide();
    ui->cutGroup->hide();
    _loadEmbySettings();
    _loadUsbCopySettings();
    _loadEncodeSettings();
    _updateEncodeBtnText();
    ui->ffmpegStatusWidget->hide();
    ui->rsyncStatusWidget->hide();
    ui->copyStatusWidget->hide();
    ui->tracksGroup->hide();
    setMouseTrackingRecursive(this, true);

    _findVlc();

    // Spinner timer
    spinnerTimer = new QTimer(this);
    connect(spinnerTimer, &QTimer::timeout, this, [&]() {
        const QString frames[] = {"|", "/", "-", "\\"};
        spinnerIndex = (spinnerIndex + 1) % 4;
        ui->spinnerLabel->setText(frames[spinnerIndex]);
        ui->rsyncSpinnerLabel->setText(frames[spinnerIndex]);
        ui->copySpinnerLabel->setText(frames[spinnerIndex]);
    });

    // USB device detection timer
    usbStatusTimer = new QTimer(this);
    connect(usbStatusTimer, &QTimer::timeout, this, [&]() {
        _updateUsbStatus();
    });
    usbStatusTimer->start(2000);
    _updateUsbStatus();

    // Home Assistant sensor push (no-op if unconfigured)
    haNetworkManager = new QNetworkAccessManager(this);
    reinitHomeAssistant();

    // Settings dialog
    auto openSettings = [this](int initialCategory) {
        SettingsDialog dlg(this, initialCategory);
        dlg.exec();

        // Reload unconditionally - harmless if nothing changed, and picks up
        // whatever was saved (or a freshly-typed, not-yet-restarted key/value).
        _loadEmbySettings();
        _loadUsbCopySettings();
        _loadEncodeSettings();
        _updateEncodeBtnText();
        reinitHomeAssistant();
        auto key = dlg.enteredTmdbApiKey();
        if (!key.isEmpty()) _tmdbApiKey = key;
    };

    connect(ui->settingsBtn, &QPushButton::clicked, this, [openSettings]() {
        openSettings(SettingsDialog::WorkingDirectoryCategory);
    });

    connect(ui->encodeSettingsBtn, &QPushButton::clicked, this, [openSettings]() {
        openSettings(SettingsDialog::EncodeCategory);
    });

    // Connect media player
    audioOutput = new QAudioOutput;
    player = new QMediaPlayer;
    player->setVideoOutput(ui->videoWidget);
    player->setAudioOutput(audioOutput);
    // QVideoWidget::sizeHint() reports the *decoded frame's* pixel size once
    // a video is loaded (e.g. 1920x1080 for Blu-ray sources). Our height
    // recompute below calls setFixedHeight(), which internally invalidates
    // the layout and forces it to re-consult every sibling's sizeHint() -
    // including that native-resolution one, which for a high-res source
    // reserves way more horizontal space than the window actually has,
    // permanently squeezing the tree panels to their minimum width with no
    // room to give back. Ignoring the horizontal sizeHint keeps the video
    // column taking only whatever width the layout has left over, same as
    // before this widget ever reported a video-shaped preferred size.
    {
        auto pol = ui->videoWidget->sizePolicy();
        pol.setHorizontalPolicy(QSizePolicy::Ignored);
        ui->videoWidget->setSizePolicy(pol);
    }
    connect(player, &QMediaPlayer::durationChanged, [&](qint64 v) {
        // Seeking is handled in the mediaStatusChanged handler below, once
        // the backend actually reports the media as loaded/seekable.
        // durationChanged can fire earlier than that (while still
        // LoadingMedia), and a setPosition() issued that early gets
        // silently dropped by the FFmpeg backend, so don't attempt it here.
        ui->videoSeek->setMaximum(v);
    });
    connect(player, &QMediaPlayer::positionChanged, [&](qint64 v) {
        ui->videoSeek->setValue(v);
        if (!ui->seekPos->hasFocus()) ui->seekPos->setText(_formatPositionMs(v));
    });
    // These are the only places the user directly moves the playhead, so
    // they're also the only places we update _mRequestedPlayerPosition
    // (besides the auto-seek machinery itself and the match-scan "ts="
    // override) — that's what gets carried forward to the next title on
    // switch. We deliberately don't try to infer "the current position"
    // from the player's own positionChanged signal: stop()/setSource() on
    // the old title and the new title's loading can emit positionChanged
    // events out of order, and there is no reliable way to tell a stale one
    // apart from a real confirmation.
    connect(ui->videoSeek, &QSlider::sliderMoved, [&](int v) {
        player->setPosition(v);
        ui->seekPos->setText(_formatPositionMs(v));
        _mRequestedPlayerPosition = v;
    });
    connect(ui->seekFwd, &QPushButton::clicked, [&] { _stepFrame(+1); });
    connect(ui->seekRev, &QPushButton::clicked, [&] { _stepFrame(-1); });
    // Manually entered position: seek when the user presses Enter.
    connect(ui->seekPos, &QLineEdit::returnPressed, [&] {
        auto parsed = _parsePositionMs(ui->seekPos->text());
        auto pos = parsed.value_or(player->position());
        auto maximum = player->duration();
        if (maximum > 0) pos = std::clamp(pos, (qint64)0, maximum);
        player->setPosition(pos);
        ui->seekPos->setText(_formatPositionMs(pos));
        _mRequestedPlayerPosition = pos;
        // Release focus so the field goes back to tracking playback live
        // (see the hasFocus() guard in the positionChanged handler above)
        // instead of appearing frozen at the just-entered position.
        ui->seekPos->clearFocus();
    });

    // Media player, when the content loads, skip to requested position.
    connect(ui->audioTrackCombo, &QComboBox::currentIndexChanged, [&](int index) {
        if (_mPopulatingAudioTrackCombo || index < 0) return;
        player->setActiveAudioTrack(index);
    });

    connect(player, &QMediaPlayer::mediaStatusChanged, [&](QMediaPlayer::MediaStatus status) {
        if (status == QMediaPlayer::LoadedMedia || status == QMediaPlayer::BufferedMedia) {
            _selectSeekableAudioTrack();
            _populateAudioTrackCombo();
            if (_mSeekPending) {
                auto maximum = player->duration();
                if (maximum > 0) {
                    auto requested = _mRequestedPlayerPosition;
                    if (maximum > 15000 && requested > maximum - 10000) {
                        requested = maximum - 10000;
                    }
                    player->setPosition(requested);
                    // Don't clear _mSeekPending on the first LoadedMedia:
                    // this backend can spontaneously drop back into
                    // LoadingMedia and reset position to 0 right after a
                    // seek lands (seeking past what's currently buffered
                    // seems to trigger a re-open), and if we call this a
                    // one-shot job that reset is never corrected. Keep
                    // reissuing the seek on every Loaded/BufferedMedia we
                    // see until we reach the stable BufferedMedia state.
                    if (status == QMediaPlayer::BufferedMedia) {
                        _mSeekPending = false;
                    }
                }
            }
        }
    });

    // Set context menu on titles
    ui->disksTree->setContextMenuPolicy(Qt::CustomContextMenu);

    connect(ui->disksTree, &QWidget::customContextMenuRequested, [&](const QPoint &pos) {
        qDebug() << "disksTree customContextMenuRequested at" << pos;
        // TODO: See if this works with the selectedItem helper fn
        auto index = ui->disksTree->indexAt(pos);
        if (!index.isValid()) {
            qDebug() << "index is not valid";
            return;
        }
        ui->disksTree->setCurrentIndex(index);

        QMenu menu;
        auto titleId = index.data(Qt::UserRole).toString().toStdString();
        auto fileName = get_filename_for_title_id(titleId.c_str());
        if (fileName) {
            std::string path(fileName);
            free_string(fileName);

            QAction * loadAction = menu.addAction(q("Load in Player"));
            connect(loadAction, &QAction::triggered, [this, path]() {
                _loadInPlayer(QString::fromStdString(path));
            });

            if (_vlcFound) {
                QAction * vlcAction = menu.addAction(q("Open in VLC"));
                connect(vlcAction, &QAction::triggered, [this, path]() {
                    QStringList args = _vlcArgs;
                    args.append(QString::fromStdString(path));
                    if (_vlcProgram == "flatpak") {
                        args.append("@@");
                    }
                    qDebug() << "Launching VLC:" << _vlcProgram << args;
                    if (!QProcess::startDetached(_vlcProgram, args)) {
                        qDebug() << "Failed to start VLC process";
                    }
                });
            }

            QAction * addToStitchAction = menu.addAction(q("Add to Stitch"));
            connect(addToStitchAction, &QAction::triggered, [path]() {
                add_to_stitch(path.c_str());
            });

            QAction * startCutAction = menu.addAction(q("Start Cut"));
            connect(startCutAction, &QAction::triggered, [this, path, titleId]() {
                if (_mCutModeActive) {
                    cancel_cut();
                }
                _loadInPlayer(QString::fromStdString(path));
                start_cut(titleId.c_str());
            });
        }

        QAction * deleteAction = menu.addAction(q("Delete Title"));
        QAction * unDeleteAction = menu.addAction(q("Undelete Title"));
        QAction * matchScanAction = nullptr;
        QAction * matchFolderAction = nullptr;
        if (index.parent().isValid()) {
            matchScanAction = menu.addAction(q("Match Scan"));
        } else {
            matchFolderAction = menu.addAction(q("Match Scan Folder"));
        }

        connect(deleteAction, &QAction::triggered, [&]() {
            // Stop the media player, if we remove the file it's accessing we'll segfault.
            player->stop();
            player->setSource(QUrl());

            auto titleId = _getIdForSelectedItemInTree(ui->disksTree);
            delete_title(titleId.c_str());
        });

        connect(unDeleteAction, &QAction::triggered, [&]() {
            auto titleId = _getIdForSelectedItemInTree(ui->disksTree);
            undelete_title(titleId.c_str());
        });

        if (matchScanAction) {
            connect(matchScanAction, &QAction::triggered, [&]() {
                auto titleId = _getIdForSelectedItemInTree(ui->disksTree);
                auto command = _encodeCommand.toStdString();
                match_scan(titleId.c_str(), command.c_str());
            });
        }

        if (matchFolderAction) {
            // A folder row's text is the folder (collection) name.
            auto folder = index.data(Qt::DisplayRole).toString().toStdString();
            connect(matchFolderAction, &QAction::triggered, [this, folder]() {
                auto command = _encodeCommand.toStdString();
                bulk_match_scan(folder.c_str(), command.c_str());
            });
        }

        menu.exec(ui->disksTree->viewport()->mapToGlobal(pos));
    });

    // Context menu for shows and episodes
    auto showMenu = [&](const QModelIndex &index, const QPoint &pos) {

        auto id = TreeRole::itemId(index).toStdString();
        qDebug() << "id from UserRole:" << q(id);

        std::string showId;
        std::string episodeId;

        if (isLeaf(index)) {
            episodeId = id;
            showId = index.parent().data(Qt::UserRole).toString().toStdString();
        } else {
            showId = id;
        }

        if (showId.empty()) return;
        qDebug() << "showId:" << q(showId) << "episodeId:" << q(episodeId);

        QMenu menu;

        if (TreeRole::statusHasFile(TreeRole::itemStatus(index))) {
            auto fileName = get_filename_for_tv_episode_id(id.c_str());
            if (fileName) {
                std::string path(fileName);
                free_string(fileName);

                QAction * loadAction = menu.addAction(q("Load in Player"));
                connect(loadAction, &QAction::triggered, [this, path]() {
                    _loadInPlayer(QString::fromStdString(path));
                });

                if (_vlcFound) {
                    QAction * vlcAction = menu.addAction(q("Open in VLC"));
                    connect(vlcAction, &QAction::triggered, [this, path]() {
                        QStringList args = _vlcArgs;
                        args.append(QString::fromStdString(path));
                        if (_vlcProgram == "flatpak") {
                            args.append("@@");
                        }
                        qDebug() << "Launching VLC:" << _vlcProgram << args;
                        if (!QProcess::startDetached(_vlcProgram, args)) {
                            qDebug() << "Failed to start VLC process";
                        }
                    });
                }
            }
        }

        QAction * uploadAction = menu.addAction(q("Upload Show (rsync)"));
        QAction * loadFromNasAction = menu.addAction(q("Load from NAS"));
        QAction * reencodeShowAction = menu.addAction(q("Re-encode Show (ffmpeg)"));
        QAction * createPortableAction = menu.addAction(q("Create Portable Version"));
        QAction * confirmShowAction = menu.addAction(q("Confirm Plays (Show)"));

        if (episodeId.empty()) {
            auto deleteMenu = menu.addMenu(q("Remove Metadata"));
            auto deleteShow = deleteMenu->addAction(q("Remove Show"));
            connect(deleteShow, &QAction::triggered, [this, showId]() {
                delete_tv_show(showId.c_str());
            });
        }

        if (!episodeId.empty()) {
            QString episodeText = index.data(Qt::DisplayRole).toString();
            QString seasonText = "Season";
            if (episodeText.startsWith("S") && episodeText.length() >= 3 && isdigit(episodeText[1].toLatin1()) && isdigit(episodeText[2].toLatin1())) {
                seasonText = "Season " + episodeText.mid(1, 2);
            }

            auto confirmAction = menu.addAction(q("Confirm Plays"));
            auto unidentifyAction = menu.addAction(q("Unidentify"));

            if (auto nextKey = get_combine_next_series_key(episodeId.c_str())) {
                std::string label = std::format("Combine with Next ({})", nextKey);
                free_string(nextKey);
                auto combineAction = menu.addAction(q(label));
                connect(combineAction, &QAction::triggered, [episodeId]() {
                    combine_tv_episode_with_next(episodeId.c_str());
                });
            }

            auto reencodeAction = menu.addAction(q("Re-encode (ffmpeg)"));

            if (has_original_for_tv_episode(episodeId.c_str())) {
                auto restoreAction = menu.addAction(q("Restore Original"));
                connect(restoreAction, &QAction::triggered, [episodeId]() {
                    restore_original_for_tv_episode(episodeId.c_str());
                });
            }

            auto deleteMenu = menu.addMenu(q("Remove Metadata"));
            auto deleteShow = deleteMenu->addAction(q("Remove Show"));
            auto deleteSeason = deleteMenu->addAction(q(std::format("Remove {}", seasonText.toStdString())));

            connect(deleteShow, &QAction::triggered, [this, showId]() {
                delete_tv_show(showId.c_str());
            });

            connect(deleteSeason, &QAction::triggered, [this, showId, episodeText]() {
                int season = 0;
                if (episodeText.startsWith("S") && episodeText.length() >= 3 && isdigit(episodeText[1].toLatin1()) && isdigit(episodeText[2].toLatin1())) {
                    season = episodeText.mid(1, 2).toInt();
                }
                if (season > 0) {
                    delete_tv_season(showId.c_str(), season);
                }
            });

            connect(confirmAction, &QAction::triggered, [episodeId]() {
                confirm_tv_episode_plays(episodeId.c_str());
            });

            connect(unidentifyAction, &QAction::triggered, [episodeId]() {
                unidentify_tv_episode(episodeId.c_str());
            });

            connect(reencodeAction, &QAction::triggered, [this, episodeId, showId]() {
                auto command = _encodeCommand.toStdString();
                auto mkvmergeCommand = _mkvmergeCommand.toStdString();
                reencode_tv_episode(episodeId.c_str(), command.c_str(), _mkvmergeRemuxEnabled, mkvmergeCommand.c_str());
                this->_encodeUploadTargets[episodeId] = showId;
                this->ffmpegQueueCount++;
                this->_updateFfmpegStatus();
            });
        }

        connect(uploadAction, &QAction::triggered, [this, showId]() {
            auto tvLoc = _embyTvLocation.toStdString();
            auto movieLoc = _embyMovieLocation.toStdString();
            rsync_show(showId.c_str(), tvLoc.c_str(), movieLoc.c_str());
            this->rsyncQueueCount++;
            this->_updateRsyncStatus();
        });

        connect(loadFromNasAction, &QAction::triggered, [this, showId]() {
            auto tvLoc = _embyTvLocation.toStdString();
            auto movieLoc = _embyMovieLocation.toStdString();
            rsync_from_nas(showId.c_str(), tvLoc.c_str(), movieLoc.c_str());
            this->rsyncQueueCount++;
            this->_updateRsyncStatus();
        });

        connect(createPortableAction, &QAction::triggered, [this, index]() {
            auto* model = dynamic_cast<QStandardItemModel *>(ui->identifiedTree->model());
            QModelIndex showIndex = isLeaf(index) ? index.parent() : index;
            std::string uploadShowId = model->data(showIndex, Qt::UserRole).toString().toStdString();
            int rows = model->rowCount(showIndex);
            if (isLeaf(index)) {
                std::string epId = TreeRole::itemId(index).toStdString();
                if (!epId.empty()) {
                    portable_encode(epId.c_str());
                    this->_encodeUploadTargets[epId] = uploadShowId;
                    this->ffmpegQueueCount++;
                }
            } else {
                // Combined episodes (S01E01-E02) share one file; only queue it once.
                std::set<std::string> queuedFiles;
                for (int i = 0; i < rows; ++i) {
                    QModelIndex epIndex = model->index(i, 0, showIndex);
                    std::string epId = model->data(epIndex, Qt::UserRole).toString().toStdString();
                    if (epId.empty()) continue;
                    // Every episode has an (often empty) slot per edition; skip the empty ones.
                    auto fileName = get_filename_for_tv_episode_id(epId.c_str());
                    if (!fileName) continue;
                    bool isNew = queuedFiles.insert(fileName).second;
                    free_string(fileName);
                    if (!isNew) continue;
                    portable_encode(epId.c_str());
                    this->_encodeUploadTargets[epId] = uploadShowId;
                    this->ffmpegQueueCount++;
                }
            }
            this->_updateFfmpegStatus();
        });

        connect(reencodeShowAction, &QAction::triggered, [this, index]() {
            auto* model = dynamic_cast<QStandardItemModel *>(ui->identifiedTree->model());
            QModelIndex showIndex = isLeaf(index) ? index.parent() : index;
            std::string uploadShowId = model->data(showIndex, Qt::UserRole).toString().toStdString();
            int rows = model->rowCount(showIndex);
            auto command = _encodeCommand.toStdString();
            auto mkvmergeCommand = _mkvmergeCommand.toStdString();
            // Combined episodes (S01E01-E02) share one file; only queue it once.
            std::set<std::string> queuedFiles;
            for (int i = 0; i < rows; ++i) {
                QModelIndex epIndex = model->index(i, 0, showIndex);
                std::string epId = model->data(epIndex, Qt::UserRole).toString().toStdString();
                if (epId.empty()) continue;
                if (has_original_for_tv_episode(epId.c_str())) continue;

                auto fileName = get_filename_for_tv_episode_id(epId.c_str());
                if (!fileName) continue;
                std::string filePath(fileName);
                free_string(fileName);
                if (!queuedFiles.insert(filePath).second) continue;

                reencode_tv_episode(epId.c_str(), command.c_str(), _mkvmergeRemuxEnabled, mkvmergeCommand.c_str());
                this->_encodeUploadTargets[epId] = uploadShowId;
                this->ffmpegQueueCount++;
            }
            this->_updateFfmpegStatus();
        });

        connect(confirmShowAction, &QAction::triggered, [this, index]() {
            auto* model = dynamic_cast<QStandardItemModel *>(ui->identifiedTree->model());
            QModelIndex showIndex = isLeaf(index) ? index.parent() : index;
            int rows = model->rowCount(showIndex);
            for (int i = 0; i < rows; ++i) {
                QModelIndex epIndex = model->index(i, 0, showIndex);
                if (epIndex.data(TreeRole::Status).toString() != "OnDisk") continue;

                std::string epId = model->data(epIndex, Qt::UserRole).toString().toStdString();
                if (!epId.empty()) {
                    confirm_tv_episode_plays(epId.c_str());
                }
            }
        });

        menu.exec(ui->identifiedTree->viewport()->mapToGlobal(pos));
    };

    // Context menu for films and their videos
    auto filmMenu = [&](const QModelIndex &index, const QPoint &pos) {

        auto id = TreeRole::itemId(index).toStdString();
        qDebug() << "id from UserRole:" << q(id);

        // A folded film is both the film and its feature presentation.
        const bool folded = isFolded(index);
        std::string filmId;
        if (isLeaf(index)) {
            filmId = index.parent().data(Qt::UserRole).toString().toStdString();
        } else {
            filmId = folded ? index.data(Qt::UserRole).toString().toStdString() : id;
        }

        if (filmId.empty()) return;

        QMenu menu;

        if (TreeRole::statusHasFile(TreeRole::itemStatus(index))) {
            auto fileName = get_filename_for_film_video_id(id.c_str());
            if (fileName) {
                std::string path(fileName);
                free_string(fileName);

                QAction * loadAction = menu.addAction(q("Load in Player"));
                connect(loadAction, &QAction::triggered, [this, path]() {
                    _loadInPlayer(QString::fromStdString(path));
                });

                if (_vlcFound) {
                    QAction * vlcAction = menu.addAction(q("Open in VLC"));
                    connect(vlcAction, &QAction::triggered, [this, path]() {
                        QStringList args = _vlcArgs;
                        args.append(QString::fromStdString(path));
                        if (_vlcProgram == "flatpak") {
                            args.append("@@");
                        }
                        qDebug() << "Launching VLC:" << _vlcProgram << args;
                        if (!QProcess::startDetached(_vlcProgram, args)) {
                            qDebug() << "Failed to start VLC process";
                        }
                    });
                }
            }
        }

        QAction * uploadAction = menu.addAction(q("Upload Film (rsync)"));
        QAction * loadFromNasAction = menu.addAction(q("Load from NAS"));
        QAction * createPortableAction = menu.addAction(q("Create Portable Version"));
        QAction * confirmFilmAction = menu.addAction(q("Confirm Plays (Film)"));

        std::string filmVideoId;
        if (isLeaf(index) || folded) {
            filmVideoId = id;
        }

        if (filmVideoId.empty()) {
            auto deleteMenu = menu.addMenu(q("Remove Metadata"));
            auto deleteFilmAction = deleteMenu->addAction(q("Remove Film"));
            auto deleteExtrasAction = deleteMenu->addAction(q("Remove special features"));
            connect(deleteFilmAction, &QAction::triggered, [filmId]() {
                delete_film(filmId.c_str());
            });
            connect(deleteExtrasAction, &QAction::triggered, [filmId]() {
                delete_film_special_features(filmId.c_str());
            });
        }

        if (!filmVideoId.empty()) {
            auto confirmAction = menu.addAction(q("Confirm Plays"));
            auto unidentifyAction = menu.addAction(q("Unidentify"));
            auto reencodeAction = menu.addAction(q("Re-encode (ffmpeg)"));

            if (has_original_for_film_video(filmVideoId.c_str())) {
                auto restoreAction = menu.addAction(q("Restore Original"));
                connect(restoreAction, &QAction::triggered, [filmVideoId]() {
                    restore_original_for_film_video(filmVideoId.c_str());
                });
            }

            auto deleteMenu = menu.addMenu(q("Remove Metadata"));
            auto deleteFilmAction = deleteMenu->addAction(q("Remove Film"));
            auto deleteVideoAction = deleteMenu->addAction(q("Remove Video"));

            connect(deleteFilmAction, &QAction::triggered, [filmId]() {
                delete_film(filmId.c_str());
            });

            if (!folded) {
                auto deleteExtrasAction = deleteMenu->addAction(q("Remove special features"));
                connect(deleteExtrasAction, &QAction::triggered, [filmId]() {
                    delete_film_special_features(filmId.c_str());
                });
            }

            connect(deleteVideoAction, &QAction::triggered, [filmVideoId]() {
                delete_film_video(filmVideoId.c_str());
            });

            connect(confirmAction, &QAction::triggered, [filmVideoId]() {
                confirm_film_video_plays(filmVideoId.c_str());
            });

            connect(unidentifyAction, &QAction::triggered, [filmVideoId]() {
                unidentify_film_video(filmVideoId.c_str());
            });

            connect(reencodeAction, &QAction::triggered, [this, filmVideoId, filmId]() {
                auto command = _encodeCommand.toStdString();
                auto mkvmergeCommand = _mkvmergeCommand.toStdString();
                reencode_film_video(filmVideoId.c_str(), command.c_str(), _mkvmergeRemuxEnabled, mkvmergeCommand.c_str());
                this->_encodeUploadTargets[filmVideoId] = filmId;
                this->ffmpegQueueCount++;
                this->_updateFfmpegStatus();
            });
        }

        connect(uploadAction, &QAction::triggered, [this, filmId]() {
            auto tvLoc = _embyTvLocation.toStdString();
            auto movieLoc = _embyMovieLocation.toStdString();
            rsync_show(filmId.c_str(), tvLoc.c_str(), movieLoc.c_str());
            this->rsyncQueueCount++;
            this->_updateRsyncStatus();
        });

        connect(loadFromNasAction, &QAction::triggered, [this, filmId]() {
            auto tvLoc = _embyTvLocation.toStdString();
            auto movieLoc = _embyMovieLocation.toStdString();
            rsync_from_nas(filmId.c_str(), tvLoc.c_str(), movieLoc.c_str());
            this->rsyncQueueCount++;
            this->_updateRsyncStatus();
        });

        connect(createPortableAction, &QAction::triggered, [this, index, folded]() {
            auto* model = dynamic_cast<QStandardItemModel *>(ui->identifiedTree->model());
            QModelIndex filmIndex = isLeaf(index) ? index.parent() : index;
            std::string uploadFilmId = model->data(filmIndex, Qt::UserRole).toString().toStdString();
            int rows = model->rowCount(filmIndex);
            if (isLeaf(index) || folded) {
                std::string videoId = TreeRole::itemId(index).toStdString();
                if (!videoId.empty()) {
                    portable_encode(videoId.c_str());
                    this->_encodeUploadTargets[videoId] = uploadFilmId;
                    this->ffmpegQueueCount++;
                }
            } else {
                for (int i = 0; i < rows; ++i) {
                    QModelIndex vIndex = model->index(i, 0, filmIndex);
                    std::string vId = model->data(vIndex, Qt::UserRole).toString().toStdString();
                    if (!vId.empty()) {
                        portable_encode(vId.c_str());
                        this->_encodeUploadTargets[vId] = uploadFilmId;
                        this->ffmpegQueueCount++;
                    }
                }
            }
            this->_updateFfmpegStatus();
        });

        connect(confirmFilmAction, &QAction::triggered, [this, index]() {
            auto* model = dynamic_cast<QStandardItemModel *>(ui->identifiedTree->model());
            QModelIndex filmIndex = isLeaf(index) ? index.parent() : index;
            int rows = model->rowCount(filmIndex);
            for (int i = 0; i < rows; ++i) {
                QModelIndex vIndex = model->index(i, 0, filmIndex);
                if (vIndex.data(TreeRole::Status).toString() != "OnDisk") continue;

                std::string vId = model->data(vIndex, Qt::UserRole).toString().toStdString();
                if (!vId.empty()) {
                    confirm_film_video_plays(vId.c_str());
                }
            }
        });

        menu.exec(ui->identifiedTree->viewport()->mapToGlobal(pos));
    };

    ui->identifiedTree->setContextMenuPolicy(Qt::CustomContextMenu);
    connect(ui->identifiedTree, &QWidget::customContextMenuRequested, [=, this](const QPoint &pos) {
        auto index = ui->identifiedTree->indexAt(pos);
        // The Films / TV Shows roots have no actions of their own.
        if (!index.isValid() || isCategory(index)) return;
        ui->identifiedTree->setCurrentIndex(index);
        if (isTvIndex(index)) showMenu(index, pos); else filmMenu(index, pos);
    });

    // Button handlers
    connect(ui->playPauseBtn, &QPushButton::clicked, [&]() {
        if (player->playbackState() == QMediaPlayer::PlayingState) player->pause();
        else player->play();
    });
    connect(player, &QMediaPlayer::playbackStateChanged, [&](QMediaPlayer::PlaybackState st) {
        ui->playPauseBtn->setText(st == QMediaPlayer::PlayingState ? "⏸" : "▶");
    });

    connect(ui->tmdbFetchBtn, &QPushButton::clicked, [&]() {
        QSettings settings;
        bool skipSeason0 = settings.value("tmdb/skipSeason0", false).toBool();
        bool skipSpecialFeatures = settings.value("tmdb/skipSpecialFeatures", false).toBool();

        QDialog dlg(this);
        dlg.setWindowTitle("TMDB Lookup");

        auto *idEdit = new QLineEdit(&dlg);
        auto *skipSeason0Check = new QCheckBox("Skip season 0", &dlg);
        skipSeason0Check->setChecked(skipSeason0);
        auto *skipSpecialFeaturesCheck = new QCheckBox("Skip special features", &dlg);
        skipSpecialFeaturesCheck->setChecked(skipSpecialFeatures);

        auto *buttons = new QDialogButtonBox(QDialogButtonBox::Ok | QDialogButtonBox::Cancel, &dlg);
        connect(buttons, &QDialogButtonBox::accepted, &dlg, &QDialog::accept);
        connect(buttons, &QDialogButtonBox::rejected, &dlg, &QDialog::reject);

        auto *layout = new QFormLayout(&dlg);
        layout->addRow("TMDB ID:", idEdit);
        layout->addRow(skipSeason0Check);
        layout->addRow(skipSpecialFeaturesCheck);
        layout->addRow(buttons);

        if (dlg.exec() != QDialog::Accepted) return;

        skipSeason0 = skipSeason0Check->isChecked();
        skipSpecialFeatures = skipSpecialFeaturesCheck->isChecked();
        settings.setValue("tmdb/skipSeason0", skipSeason0);
        settings.setValue("tmdb/skipSpecialFeatures", skipSpecialFeatures);

        if (idEdit->text().isEmpty()) return;

        auto idStd = idEdit->text().toStdString();
        auto apiKeyEdit = _tmdbApiKey.toStdString();
        auto id = idStd.c_str();
        auto apiKey = apiKeyEdit.c_str();

        // The ID could be a film or a show; the worker works out which (and asks if it's both).
        lookup_tmdb(id, apiKey, skipSeason0, skipSpecialFeatures);
    });

    connect(ui->identifyBtn, &QPushButton::clicked, [&]() {
        // What the file is being identified as comes from the selected identified item.
        auto selected = ui->identifiedTree->currentIndex();
        if (!isLeaf(selected) && !(isFolded(selected) && !isTvIndex(selected))) return;

        auto to = _getIdForSelectedItemInTree(ui->identifiedTree);
        auto from = _getIdForSelectedItemInTree(ui->disksTree);

        if (isTvIndex(selected))
            map_tv_episode(from.c_str(), to.c_str());
        else
            map_film_video(from.c_str(), to.c_str());
    });

    connect(ui->copyUsbBtn, &QPushButton::clicked, [&]() {
        copy_from_usb(_deleteUsbAfterCopy);
        this->copyQueueCount++;
        this->_updateCopyStatus();
    });

    connect(ui->importBtn, &QPushButton::clicked, [&]() {
        // QFileDialog has no built-in "file or folder" mode, and the closest hack
        // (Directory mode with ShowDirsOnly off) still disables Choose the moment
        // a file is highlighted - Qt's own internal slot re-disables it based on
        // fileMode, so it can't be fixed by re-enabling it ourselves. Offer a
        // small menu of two native dialogs instead.
        QMenu menu;
        auto fileAction = menu.addAction(q("Import File..."));
        auto folderAction = menu.addAction(q("Import Folder..."));
        auto chosen = menu.exec(ui->importBtn->mapToGlobal(QPoint(0, ui->importBtn->height())));
        if (!chosen) return;

        QString path;
        if (chosen == fileAction) {
            path = QFileDialog::getOpenFileName(this, "Import File", QString(), "Video files (*.mkv *.webm)");
        } else if (chosen == folderAction) {
            path = QFileDialog::getExistingDirectory(this, "Import Folder");
        }
        if (path.isEmpty()) return;

        auto pathStd = path.toStdString();
        import_path(pathStd.c_str());
        this->copyQueueCount++;
        this->_updateCopyStatus();
    });

    connect(ui->restoreBtn, &QPushButton::clicked, [&]() {
        initial_load();
    });

    connect(ui->fileInventoryBtn, &QPushButton::clicked, [&]() {
        file_inventory();
    });

    QSettings settings;
    restoreGeometry(settings.value("geometry").toByteArray());
    restoreState(settings.value("windowState").toByteArray());
}

MainWindow::~MainWindow()
{
    delete ui;
}

void MainWindow::closeEvent(QCloseEvent *event)
{
    QSettings settings;
    settings.setValue("geometry", saveGeometry());
    settings.setValue("windowState", saveState());
    QMainWindow::closeEvent(event);
}

bool MainWindow::eventFilter(QObject *watched, QEvent *event)
{
    return QMainWindow::eventFilter(watched, event);
}

void MainWindow::mouseReleaseEvent(QMouseEvent *event)
{
    appModel->resetDrag();
}

void MainWindow::mouseMoveEvent(QMouseEvent *event)
{
    if (!(event->buttons() & Qt::LeftButton)) {
        return;
    }

    QPoint pos = event->pos();
    if (!appModel->isDragActive()) {
        appModel->setInitialDragData(
            pos.x(),
            ui->disksTree->width(),
            ui->identifiedTree->width()
        );
    } else {
        appModel->setDragCurrentX(pos.x());
    }

    auto offset = appModel->getCurrentDragXOffset();
    if (offset != 0) {
        auto treesMask = appModel->getTreesMask();
        if (treesMask & 1) {
            qDebug() << "Setting identifiedTree to" << appModel->getCurrentShowsTreeWidth();
            ui->identifiedTree->setMaximumWidth(appModel->getCurrentShowsTreeWidth());
        }
        if (treesMask & 2) {
            qDebug() << "Setting disksTree to" << appModel->getCurrentDisksTreeWidth();
            ui->disksTree->setMaximumWidth(appModel->getCurrentDisksTreeWidth());
        }
    }

    QWidget::mouseMoveEvent(event);
}

// Pulls a "key=value" field (whitespace-terminated) out of a status line,
// e.g. extracting "73.2%" from "... progress=73.2% eta=00:12:34".
static std::optional<std::string> _extractStatusField(const std::string& line, const std::string& key) {
    auto pat = key + "=";
    auto idx = line.find(pat);
    if (idx == std::string::npos) return std::nullopt;
    auto start = idx + pat.size();
    auto end = line.find_first_of(" \t", start);
    if (end == std::string::npos) end = line.size();
    if (end == start) return std::nullopt;
    return line.substr(start, end - start);
}

namespace {
struct ProgressInfo {
    std::string display;
    bool hasProgress = false;
    double percent = 0.0;
};
}

// Parses an "H:MM:SS" (or "HH:MM:SS") duration string, as emitted by both the
// ffmpeg and rsync progress augmenters, into a second count.
static std::optional<qint64> _parseDurationSeconds(const std::string& s) {
    std::vector<std::string> parts;
    size_t start = 0;
    while (true) {
        auto pos = s.find(':', start);
        parts.push_back(s.substr(start, pos == std::string::npos ? std::string::npos : pos - start));
        if (pos == std::string::npos) break;
        start = pos + 1;
    }
    if (parts.size() != 3) return std::nullopt;
    bool ok1 = false, ok2 = false, ok3 = false;
    qint64 h = QString::fromStdString(parts[0]).toLongLong(&ok1);
    qint64 m = QString::fromStdString(parts[1]).toLongLong(&ok2);
    qint64 sec = QString::fromStdString(parts[2]).toLongLong(&ok3);
    if (!ok1 || !ok2 || !ok3) return std::nullopt;
    return h * 3600 + m * 60 + sec;
}

// Strips the machine-readable "progress=" / "eta=" tokens (appended by the
// worker to ffmpeg and rsync status lines) out of the raw line, replacing
// "eta=" (a remaining-time duration) with the human-readable clock time it
// resolves to, e.g. "(ETA 08:16)", and reports the percent so the caller can
// drive a QProgressBar.
static ProgressInfo _parseProgressLine(const std::string& rawOutput) {
    ProgressInfo info;
    info.display = rawOutput;

    if (auto progressStr = _extractStatusField(rawOutput, "progress")) {
        auto idx = info.display.find(" progress=");
        if (idx != std::string::npos) info.display.erase(idx);
        bool ok = false;
        double pct = QString::fromStdString(*progressStr).chopped(1).toDouble(&ok);
        if (ok) {
            info.hasProgress = true;
            info.percent = pct;
        }
    }
    if (auto etaStr = _extractStatusField(rawOutput, "eta")) {
        if (auto secs = _parseDurationSeconds(*etaStr)) {
            auto etaTime = QDateTime::currentDateTime().addSecs(*secs);
            info.display += std::format(" (ETA {})", etaTime.toString("HH:mm").toStdString());
        }
    }
    return info;
}

// Points a progress bar at the given percentage and hides the adjacent text
// spinner while it's visible (they'd otherwise be redundant motion).
static void _applyProgress(const ProgressInfo& info, QProgressBar* bar, QLabel* spinnerLabel) {
    if (info.hasProgress) {
        bar->setRange(0, 1000);
        bar->setValue(static_cast<int>(info.percent * 10.0));
        bar->show();
        spinnerLabel->hide();
    } else {
        bar->hide();
        spinnerLabel->show();
    }
}

void MainWindow::_updateFfmpegStatus() {
    qDebug() << "_updateFfmpegStatus: active=" << ffmpegActiveCount << "queue=" << ffmpegQueueCount << "output=" << q(lastFfmpegOutput);
    if (ffmpegActiveCount > 0 || ffmpegQueueCount > 0 || lastFfmpegOutput.starts_with("Error:")) {
        ui->ffmpegStatusWidget->show();
        if (ffmpegActiveCount > 0) {
            spinnerTimer->start(250);
            std::string prefix = "Encoding";
            if (lastFfmpegOutput.find("Match Scan") != std::string::npos) {
                prefix = "Scanning";
            }

            auto info = _parseProgressLine(lastFfmpegOutput);
            auto status = info.display.empty()
                ? std::format("{}: {} ({} in queue)", prefix, currentEncodingFile, ffmpegQueueCount)
                : std::format("{}: {} | {} ({} in queue)", prefix, currentEncodingFile, info.display, ffmpegQueueCount);
            ui->statusLabel->setText(q(status));
            _applyProgress(info, ui->ffmpegProgressBar, ui->spinnerLabel);
        } else if (ffmpegQueueCount > 0) {
            if (rsyncActiveCount == 0 && copyActiveCount == 0) spinnerTimer->stop();
            ui->spinnerLabel->setText("-");
            ui->spinnerLabel->show();
            ui->statusLabel->setText(q(std::format("Waiting: {} jobs in queue", ffmpegQueueCount)));
            ui->ffmpegProgressBar->hide();
        } else {
            if (rsyncActiveCount == 0 && copyActiveCount == 0) spinnerTimer->stop();
            ui->spinnerLabel->setText("!");
            ui->spinnerLabel->show();
            ui->statusLabel->setText(q(lastFfmpegOutput));
            ui->ffmpegProgressBar->hide();
        }
    } else {
        ui->ffmpegStatusWidget->hide();
        ui->ffmpegProgressBar->hide();
        if (rsyncActiveCount == 0 && copyActiveCount == 0) spinnerTimer->stop();
    }
}

void MainWindow::_updateRsyncStatus() {
    qDebug() << "_updateRsyncStatus: active=" << rsyncActiveCount << "queue=" << rsyncQueueCount << "output=" << q(lastRsyncOutput);
    if (rsyncActiveCount > 0 || rsyncQueueCount > 0 || lastRsyncOutput.starts_with("Error:")) {
        ui->rsyncStatusWidget->show();
        if (rsyncActiveCount > 0) {
            spinnerTimer->start(250);
            auto info = _parseProgressLine(lastRsyncOutput);
            auto status = info.display.empty()
                ? std::format("rsync: {} ({} in queue)", currentRsyncFile, rsyncQueueCount)
                : std::format("rsync: {} | {} ({} in queue)", currentRsyncFile, info.display, rsyncQueueCount);
            ui->rsyncStatusLabel->setText(q(status));
            _applyProgress(info, ui->rsyncProgressBar, ui->rsyncSpinnerLabel);
        } else if (rsyncQueueCount > 0) {
            if (ffmpegActiveCount == 0 && copyActiveCount == 0) spinnerTimer->stop();
            ui->rsyncSpinnerLabel->setText("-");
            ui->rsyncSpinnerLabel->show();
            ui->rsyncStatusLabel->setText(q(std::format("Waiting: {} rsync jobs in queue", rsyncQueueCount)));
            ui->rsyncProgressBar->hide();
        } else {
            if (ffmpegActiveCount == 0 && copyActiveCount == 0) spinnerTimer->stop();
            ui->rsyncSpinnerLabel->setText("!");
            ui->rsyncSpinnerLabel->show();
            ui->rsyncStatusLabel->setText(q(lastRsyncOutput));
            ui->rsyncProgressBar->hide();
        }
    } else {
        ui->rsyncStatusWidget->hide();
        ui->rsyncProgressBar->hide();
        if (ffmpegActiveCount == 0 && copyActiveCount == 0) spinnerTimer->stop();
    }
}

void MainWindow::_updateCopyStatus() {
    qDebug() << "_updateCopyStatus: active=" << copyActiveCount << "queue=" << copyQueueCount << "output=" << q(lastCopyOutput);
    ui->copyUsbBtn->setEnabled(_mUsbPresent && copyActiveCount == 0 && copyQueueCount == 0);
    ui->importBtn->setEnabled(copyActiveCount == 0 && copyQueueCount == 0);
    if (copyActiveCount > 0 || copyQueueCount > 0 || lastCopyOutput.starts_with("Error:")) {
        ui->copyStatusWidget->show();
        if (copyActiveCount > 0) {
            spinnerTimer->start(250);
            // "Copying ...", "Deleting ...", and "Importing ..." are already
            // self-describing; only prefix the generic ones (progress-less
            // status lines, errors) with "Copy:".
            bool selfDescribing = lastCopyOutput.starts_with("Copying") || lastCopyOutput.starts_with("Deleting") || lastCopyOutput.starts_with("Importing");
            auto status = lastCopyOutput.empty()
                ? std::string("Copying from USB...")
                : (selfDescribing ? lastCopyOutput : std::format("Copy: {}", lastCopyOutput));
            ui->copyStatusLabel->setText(q(status));
        } else if (copyQueueCount > 0) {
            if (ffmpegActiveCount == 0 && rsyncActiveCount == 0) spinnerTimer->stop();
            ui->copySpinnerLabel->setText("-");
            ui->copyStatusLabel->setText(q(std::format("Waiting: {} copy jobs in queue", copyQueueCount)));
        } else {
            if (ffmpegActiveCount == 0 && rsyncActiveCount == 0) spinnerTimer->stop();
            ui->copySpinnerLabel->setText("!");
            ui->copyStatusLabel->setText(q(lastCopyOutput));
        }
    } else {
        ui->copyStatusWidget->hide();
        if (ffmpegActiveCount == 0 && rsyncActiveCount == 0) spinnerTimer->stop();
    }
}

// Reads ~/.config/rkworkbench/home_assistant.json (same config-dir convention
// the worker uses for tmdb.key). Absent or unparsable config just leaves the
// feature disabled rather than erroring, since it's opt-in.
void MainWindow::_loadHomeAssistantConfig() {
    auto path = QDir::homePath().toStdString() + "/.config/rkworkbench/home_assistant.json";
    std::ifstream file(path);
    if (!file.is_open()) {
        qDebug() << "Home Assistant config not found at" << q(path) << "- sensor push disabled";
        return;
    }

    std::string contents((std::istreambuf_iterator<char>(file)), std::istreambuf_iterator<char>());
    try {
        auto j = json::parse(contents);
        _haBaseUrl = q(j.value("base_url", ""));
        _haToken = q(j.value("token", ""));
    } catch (const std::exception& e) {
        qDebug() << "Failed to parse Home Assistant config:" << e.what();
        return;
    }

    if (_haBaseUrl.endsWith('/')) _haBaseUrl.chop(1);
    _haConfigured = !_haBaseUrl.isEmpty() && !_haToken.isEmpty();
    if (!_haConfigured) {
        qDebug() << "Home Assistant config missing base_url/token - sensor push disabled";
    }
}

// Sets a single HA sensor's state via the REST API (POST /api/states/<entity_id>).
// Fire-and-forget: errors are logged, not surfaced, since this is a best-effort
// monitoring side channel and shouldn't interrupt encoding/rsync on a flaky network.
void MainWindow::_postHomeAssistantState(const QString &entityId, double state, const QString &unit, const QString &friendlyName) {
    if (!_haConfigured) return;

    QNetworkRequest request(QUrl(_haBaseUrl + "/api/states/" + entityId));
    request.setHeader(QNetworkRequest::ContentTypeHeader, "application/json");
    request.setRawHeader("Authorization", ("Bearer " + _haToken).toUtf8());

    json body;
    body["state"] = state;
    body["attributes"]["unit_of_measurement"] = unit.toStdString();
    body["attributes"]["friendly_name"] = friendlyName.toStdString();

    auto* reply = haNetworkManager->post(request, QByteArray::fromStdString(body.dump()));
    connect(reply, &QNetworkReply::finished, reply, [reply]() {
        if (reply->error() != QNetworkReply::NoError) {
            qDebug() << "Home Assistant push failed:" << reply->errorString();
        }
        reply->deleteLater();
    });
}

// Pushed on a 30s timer regardless of activity, so idle/zero states reach HA
// too - that's what lets an HA automation notice the queues drained and fire
// a "job's done" notification. Queue depth includes the in-flight job (not
// just what's waiting) so it reads 0 only once everything has finished.
void MainWindow::_pushHomeAssistantSensors() {
    if (!_haConfigured) return;

    double encodeProgress = 0.0;
    if (ffmpegActiveCount > 0) {
        auto info = _parseProgressLine(lastFfmpegOutput);
        if (info.hasProgress) encodeProgress = info.percent;
    }

    double rsyncProgress = 0.0;
    if (rsyncActiveCount > 0) {
        auto info = _parseProgressLine(lastRsyncOutput);
        if (info.hasProgress) rsyncProgress = info.percent;
    }

    _postHomeAssistantState("sensor.rkwb_encode_progress", encodeProgress, "%", "rkwb Encode Progress");
    _postHomeAssistantState("sensor.rkwb_encode_queue", ffmpegQueueCount + (ffmpegActiveCount > 0 ? 1 : 0), "jobs", "rkwb Encode Queue Depth");
    _postHomeAssistantState("sensor.rkwb_rsync_progress", rsyncProgress, "%", "rkwb Rsync Progress");
    _postHomeAssistantState("sensor.rkwb_rsync_queue", rsyncQueueCount + (rsyncActiveCount > 0 ? 1 : 0), "jobs", "rkwb Rsync Queue Depth");
}

// Tears down any existing push timer and reloads from disk - called at
// startup and again whenever SettingsDialog closes, so a change takes effect
// immediately without restarting the app.
void MainWindow::reinitHomeAssistant() {
    if (haPushTimer) {
        haPushTimer->stop();
        haPushTimer->deleteLater();
        haPushTimer = nullptr;
    }
    _haConfigured = false;
    _haBaseUrl.clear();
    _haToken.clear();

    _loadHomeAssistantConfig();
    if (_haConfigured) {
        haPushTimer = new QTimer(this);
        connect(haPushTimer, &QTimer::timeout, this, [this]() {
            _pushHomeAssistantSensors();
        });
        haPushTimer->start(30000);
        _pushHomeAssistantSensors();
    }
}

// Reads ~/.config/rkworkbench/emby.json. Absent config falls back to the
// defaults this app has always shipped with, so existing users see no
// behavior change until they open Settings and save their own values.
void MainWindow::_loadEmbySettings() {
    _embyTvLocation = "root@10.4.6.2:/mnt/user/emby/tv";
    _embyMovieLocation = "root@10.4.6.2:/mnt/user/emby/movies";
    _rsyncAfterEncode = false;

    auto path = QDir::homePath().toStdString() + "/.config/rkworkbench/emby.json";
    std::ifstream file(path);
    if (!file.is_open()) return;

    std::string contents((std::istreambuf_iterator<char>(file)), std::istreambuf_iterator<char>());
    try {
        auto j = json::parse(contents);
        _embyTvLocation = q(j.value("tv_location", _embyTvLocation.toStdString()));
        _embyMovieLocation = q(j.value("movie_location", _embyMovieLocation.toStdString()));
        _rsyncAfterEncode = j.value("rsync_after_encode", false);
    } catch (const std::exception& e) {
        qDebug() << "Failed to parse Emby config:" << e.what();
    }
}

// Reads ~/.config/rkworkbench/usb.json, written by SettingsDialog.
void MainWindow::_loadUsbCopySettings() {
    _deleteUsbAfterCopy = false;

    auto path = QDir::homePath().toStdString() + "/.config/rkworkbench/usb.json";
    std::ifstream file(path);
    if (!file.is_open()) return;

    std::string contents((std::istreambuf_iterator<char>(file)), std::istreambuf_iterator<char>());
    try {
        auto j = json::parse(contents);
        _deleteUsbAfterCopy = j.value("delete_after_copy", false);
    } catch (const std::exception& e) {
        qDebug() << "Failed to parse USB copy config:" << e.what();
    }
}

// Reads ~/.config/rkworkbench/encode.json, written by SettingsDialog. Absent
// config falls back to the NVENC HEVC preset this app has always defaulted to.
void MainWindow::_loadEncodeSettings() {
    _encodeCommand = "ffmpeg -hwaccel cuda -i ${in} -map 0 -c:v hevc_nvenc -preset p7 -rc vbr -cq 18 -pix_fmt p010le -c:a copy -c:s copy -c:d copy ${out}";
    _encodePresetLabel = "NVENC HEVC";
    _mkvmergeRemuxEnabled = true;
    _mkvmergeCommand = "mkvmerge -o ${out} --no-audio --no-subtitles --no-chapters ${video} --no-video ${in}";

    auto path = QDir::homePath().toStdString() + "/.config/rkworkbench/encode.json";
    std::ifstream file(path);
    if (!file.is_open()) return;

    std::string contents((std::istreambuf_iterator<char>(file)), std::istreambuf_iterator<char>());
    try {
        auto j = json::parse(contents);
        _encodeCommand = q(j.value("command", _encodeCommand.toStdString()));
        _encodePresetLabel = q(j.value("template_label", _encodePresetLabel.toStdString()));
        _mkvmergeRemuxEnabled = j.value("mkvmerge_remux_enabled", _mkvmergeRemuxEnabled);
        _mkvmergeCommand = q(j.value("mkvmerge_command", _mkvmergeCommand.toStdString()));
    } catch (const std::exception& e) {
        qDebug() << "Failed to parse encode config:" << e.what();
    }
}

void MainWindow::_updateEncodeBtnText() {
    ui->encodeSettingsBtn->setText(q(std::format("Encode Preset\n({})", _encodePresetLabel.toStdString())));
}

bool MainWindow::hasActiveJobs() const {
    return ffmpegActiveCount > 0 || ffmpegQueueCount > 0
        || rsyncActiveCount > 0 || rsyncQueueCount > 0
        || copyActiveCount > 0 || copyQueueCount > 0;
}

std::string MainWindow::workingDirPath() const {
    return appModel->workingDirPath();
}

void MainWindow::_updateUsbStatus() {
    // Don't poll while a copy is in flight; the source files are being read.
    if (copyActiveCount > 0 || copyQueueCount > 0) {
        return;
    }

    auto raw = usb_status();
    if (!raw) {
        return;
    }
    std::string statusJson(raw);
    free_string(raw);

    bool present = false;
    std::string label;
    int titleCount = 0;
    double gb = 0.0;

    try {
        auto status = json::parse(statusJson);
        present = status.value("present", false);
        label = status.value("label", std::string());
        titleCount = status.value("title_count", 0);
        auto totalBytes = status.value("total_bytes", 0ULL);
        gb = static_cast<double>(totalBytes) / (1024.0 * 1024.0 * 1024.0);
    } catch (const json::exception& e) {
        qDebug() << "Failed to parse usb_status response:" << q(statusJson) << q(e.what());
        return;
    }

    _mUsbPresent = present;
    ui->copyUsbBtn->setEnabled(present && titleCount > 0);

    if (!present) {
        ui->copyUsbBtn->setText(q("Copy from\nUSB"));
    } else if (titleCount == 0) {
        ui->copyUsbBtn->setText(q(std::format("Copy from\nUSB\n({})\nno titles", label)));
    } else {
        ui->copyUsbBtn->setText(q(std::format("Copy from\nUSB\n({})\n{}x {:.1f}G", label, titleCount, gb)));
    }
}

void MainWindow::_findVlc() {
    if (_vlcFound) return;

    // Try standard vlc
    QProcess which;
    which.start("which", {"vlc"});
    which.waitForFinished();
    if (which.exitCode() == 0) {
        _vlcProgram = "vlc";
        _vlcArgs = {};
        _vlcFound = true;
        qDebug() << "Found vlc in PATH";
        return;
    }

    // Try flatpak
    which.start("which", {"flatpak"});
    which.waitForFinished();
    if (which.exitCode() == 0) {
        QProcess fpList;
        fpList.start("flatpak", {"list", "--columns=application"});
        fpList.waitForFinished();
        QString output = fpList.readAllStandardOutput();
        if (output.contains("org.videolan.VLC")) {
            _vlcProgram = "flatpak";
            // We use the user's recommended flags, but omit branch/arch for portability.
            // We include --file-forwarding and @@u as they are key for flatpak file access.
            _vlcArgs = {"run", "--file-forwarding", "org.videolan.VLC", "--started-from-file", "@@u"};
            _vlcFound = true;
            qDebug() << "Found org.videolan.VLC in flatpak";
            return;
        }
    }

    qDebug() << "VLC not found (neither 'vlc' in PATH nor 'org.videolan.VLC' in flatpak)";
}

// Fills the right-hand pane's local file details.
void MainWindow::_setFileInfo(const QString &path, const QString &format) {
    QFileInfo fi(path);
    ui->metadataPath->setText(QString("Path: %1").arg(path));
    ui->metadataSize->setText(fi.exists() ? QString("Size: %1").arg(QLocale().formattedDataSize(fi.size())) : "");
    ui->metadataFormat->setText(format.isEmpty() ? "" : QString("Format: %1").arg(format));
}

void MainWindow::_clearMetadataPanel() {
    ui->metadataStill->clear();
    ui->metadataTitle->clear();
    ui->metadataDate->clear();
    ui->metadataLanguage->clear();
    ui->metadataRuntime->clear();
    ui->metadataPortable->clear();
    ui->metadataOverview->clear();
    ui->metadataPath->clear();
    ui->metadataSize->clear();
    ui->metadataFormat->clear();
    ui->tracksGroup->hide();
    
    QLayoutItem *item;
    while ((item = ui->tracksLayout->takeAt(0)) != nullptr) {
        if (item->widget()) {
            delete item->widget();
        }
        delete item;
    }
}

// Dolby TrueHD/Atmos (and other lossless/stateful codecs) can only be decoded
// cleanly starting at a "major sync" frame. Blu-ray rips default to these
// tracks, so scrubbing to an arbitrary position lands the decoder mid-stream,
// producing corrupted "pip" audio and confusing the player's A/V clock into
// racing video ahead to catch up. DVD rips only ever carry AC3/MPEG audio,
// which decodes cleanly from any frame, so they never hit this. Prefer a
// non-lossless track (MakeMKV always also muxes an AC3 core) so previewing
// stays reliable; this only affects the in-app preview, not the archival
// ffmpeg encode, which still copies the original lossless track untouched.
void MainWindow::_selectSeekableAudioTrack() {
    auto tracks = player->audioTracks();
    if (tracks.isEmpty()) return;

    int active = player->activeAudioTrack();
    if (active < 0 || active >= tracks.size()) return;

    auto isUnseekable = [](const QMediaMetaData &meta) {
        auto codec = meta.value(QMediaMetaData::AudioCodec);
        if (!codec.isValid()) return false;
        auto audioCodec = codec.value<QMediaFormat::AudioCodec>();
        return audioCodec == QMediaFormat::AudioCodec::DolbyTrueHD
            || audioCodec == QMediaFormat::AudioCodec::FLAC
            || audioCodec == QMediaFormat::AudioCodec::ALAC;
    };

    if (!isUnseekable(tracks[active])) return;

    QString activeLanguage = tracks[active].stringValue(QMediaMetaData::Language);
    int fallback = -1;
    for (int i = 0; i < tracks.size(); i++) {
        if (i == active || isUnseekable(tracks[i])) continue;
        if (fallback < 0) fallback = i;
        if (tracks[i].stringValue(QMediaMetaData::Language) == activeLanguage) {
            fallback = i;
            break;
        }
    }

    if (fallback >= 0) {
        qDebug() << "Switching away from lossless audio track" << active << "to seek-friendly track" << fallback;
        player->setActiveAudioTrack(fallback);
    }
}

// Steps exactly one frame. The player only takes milliseconds, so work on the
// frame grid: find the frame the current position falls in, move to the
// neighbouring frame, and seek to that frame's *midpoint* so ms rounding in
// the backend can't land us back in the frame we started from.
void MainWindow::_stepFrame(int direction) {
    double fps = player->metaData().value(QMediaMetaData::VideoFrameRate).toDouble();
    if (fps < 1.0 || fps > 240.0) fps = 24000.0 / 1001.0;
    if (player->playbackState() == QMediaPlayer::PlayingState) player->pause();
    // Base on the last requested position if the player hasn't caught up with
    // a seek yet, so rapid clicks keep advancing rather than repeating.
    qint64 cur = _mLastStepTarget >= 0 && _mStepTimer.isValid() && _mStepTimer.elapsed() < 400
        ? _mLastStepTarget : player->position();
    qint64 frame = (qint64)std::floor(cur * fps / 1000.0) + direction;
    if (frame < 0) frame = 0;
    qint64 pos = (qint64)std::ceil((frame + 0.5) * 1000.0 / fps);
    auto maximum = player->duration();
    if (maximum > 0) pos = std::min(pos, maximum);
    _mLastStepTarget = pos;
    _mStepTimer.restart();
    player->setPosition(pos);
    ui->seekPos->setText(_formatPositionMs(pos));
    _mRequestedPlayerPosition = pos;
}

void MainWindow::_populateAudioTrackCombo() {
    _mPopulatingAudioTrackCombo = true;
    ui->audioTrackCombo->clear();

    auto tracks = player->audioTracks();
    for (int i = 0; i < tracks.size(); i++) {
        QString label = QString("Track %1").arg(i + 1);

        QString lang = tracks[i].stringValue(QMediaMetaData::Language);
        if (!lang.isEmpty()) label += QString(" - %1").arg(lang);

        auto codec = tracks[i].value(QMediaMetaData::AudioCodec);
        if (codec.isValid()) {
            label += QString(" (%1)").arg(QMediaFormat::audioCodecName(codec.value<QMediaFormat::AudioCodec>()));
        }

        QString title = tracks[i].stringValue(QMediaMetaData::Title);
        if (!title.isEmpty()) label += QString(" - %1").arg(title);

        ui->audioTrackCombo->addItem(label);
    }

    ui->audioTrackCombo->setEnabled(tracks.size() > 1);

    int active = player->activeAudioTrack();
    if (active >= 0 && active < ui->audioTrackCombo->count()) {
        ui->audioTrackCombo->setCurrentIndex(active);
    }

    _mPopulatingAudioTrackCombo = false;
}

void MainWindow::_loadInPlayer(QString path) {
    player->stop();
    ui->audioTrackCombo->clear();
    player->setSource(QUrl::fromLocalFile(path));
    player->setPlaybackRate(1.0);
    player->play();
    player->pause();
}


void MainWindow::processMessage(std::string message) {
    qDebug() << "[ cpp] incoming message:" << message;
    if (message == "\"WorkerReady\"") {
        initial_load();
    } else if (message == "\"ClearTrees\"") {
        _clearTrees();
    } else if (message == "\"CutSessionEnded\"") {
        _mCutModeActive = false;
        ui->cutBtn->hide();
        ui->cutGroup->hide();
        ui->cutSegmentsTable->setRowCount(0);
        ui->videoSeek->setChapterMarksMs({});
        ui->videoSeek->setCutPointMarksMs({});
    }

    // The message is (probably) JSON
    json m;
    try {
        m = json::parse(message);
    } catch (...) {
        return;
    }

    try {
        if (m.contains("CommandStarted")) {
            lastFfmpegOutput = "";
            auto req = m["CommandStarted"];
            if (req.contains("ReencodeRequest")) {
                std::string id = req["ReencodeRequest"].is_array() ? req["ReencodeRequest"][0].get<std::string>() : req["ReencodeRequest"].get<std::string>();
                auto fileName = get_filename_for_tv_episode_id(id.c_str());
                if (fileName) {
                    currentEncodingFile = fileName;
                    free_string(fileName);
                }
                
                ffmpegQueueCount = std::max(0, ffmpegQueueCount - 1);
                ffmpegActiveCount++;
                _updateFfmpegStatus();
            }
            if (req.contains("RsyncRequest") || req.contains("RsyncFromNasRequest")) {
                lastRsyncOutput = "";
                std::string key = req.contains("RsyncRequest") ? "RsyncRequest" : "RsyncFromNasRequest";
                auto args = req[key];
                std::string id = args[0].get<std::string>();
                currentRsyncFile = id;
                rsyncQueueCount = std::max(0, rsyncQueueCount - 1);
                rsyncActiveCount++;
                _updateRsyncStatus();
            }
            if (req.contains("ReencodeFilmRequest")) {
                std::string id = req["ReencodeFilmRequest"].is_array() ? req["ReencodeFilmRequest"][0].get<std::string>() : req["ReencodeFilmRequest"].get<std::string>();
                auto fileName = get_filename_for_film_video_id(id.c_str());
                if (fileName) {
                    currentEncodingFile = fileName;
                    free_string(fileName);
                }

                ffmpegQueueCount = std::max(0, ffmpegQueueCount - 1);
                ffmpegActiveCount++;
                _updateFfmpegStatus();
            }
            if (req.contains("PortableEncodeRequest")) {
                std::string id = req["PortableEncodeRequest"].is_array() ? req["PortableEncodeRequest"][0].get<std::string>() : req["PortableEncodeRequest"].get<std::string>();
                auto fileName = get_filename_for_tv_episode_id(id.c_str());
                if (!fileName) {
                    fileName = get_filename_for_film_video_id(id.c_str());
                }

                if (fileName) {
                    currentEncodingFile = std::string(fileName) + " (Portable)";
                    free_string(fileName);
                }

                ffmpegQueueCount = std::max(0, ffmpegQueueCount - 1);
                ffmpegActiveCount++;
                _updateFfmpegStatus();
            }
            if (req.contains("MatchScan")) {
                std::string id = req["MatchScan"].is_array() ? req["MatchScan"][0].get<std::string>() : req["MatchScan"].get<std::string>();
                auto fileName = get_filename_for_title_id(id.c_str());
                if (fileName) {
                    currentEncodingFile = fileName;
                    free_string(fileName);
                }

                ffmpegActiveCount++;
                _updateFfmpegStatus();
            }
            if (req.contains("BulkMatchScan")) {
                auto folder = req["BulkMatchScan"].is_array() ? req["BulkMatchScan"][0].get<std::string>() : req["BulkMatchScan"].get<std::string>();
                currentEncodingFile = folder;
                ffmpegActiveCount++;
                _updateFfmpegStatus();
            }
            if (req == "PerformStitch") {
                currentEncodingFile = "Stitch Operation";
                ffmpegQueueCount = std::max(0, ffmpegQueueCount - 1);
                ffmpegActiveCount++;
                _updateFfmpegStatus();
            }
            if (req.contains("ProcessCuts")) {
                currentEncodingFile = "Cut Operation";
                ffmpegQueueCount = std::max(0, ffmpegQueueCount - 1);
                ffmpegActiveCount++;
                _updateFfmpegStatus();
            }
            if (req.contains("CopyFromUsb") || req.contains("ImportPath")) {
                lastCopyOutput = "";
                copyQueueCount = std::max(0, copyQueueCount - 1);
                copyActiveCount++;
                _updateCopyStatus();
            }
        }
    } catch (...) {}

    try {
        if (m.contains("FileInventory")) {
            _showFileInventory(m["FileInventory"]["entries"]);
        }
    } catch (...) {}

    try {
        if (m.contains("InventoryFileDeleted") && _inventoryTable) {
            auto id = q(m["InventoryFileDeleted"]["id"].get<std::string>());
            for (int r = 0; r < _inventoryTable->rowCount(); ++r) {
                if (_inventoryTable->item(r, 2)->data(Qt::UserRole).toString() == id) {
                    _inventoryTable->removeRow(r);
                    break;
                }
            }
            _updateInventorySummary();
        }
    } catch (...) {}

    try {
        if (m.contains("ChooseTmdbMatch")) {
            auto &c = m["ChooseTmdbMatch"];
            auto describe = [](const json &p) {
                QString name = q(p["name"].get<std::string>());
                QString year = q(p["year"].get<std::string>());
                QString overview = q(p["overview"].get<std::string>());
                if (overview.length() > 220) overview = overview.left(220).trimmed() + "...";
                return QString("%1%2\n%3").arg(name, year.isEmpty() ? "" : " (" + year + ")", overview);
            };
            auto id = c["tmdb_id"].get<std::string>();

            QMessageBox box(this);
            box.setIcon(QMessageBox::Question);
            box.setWindowTitle("Which one?");
            box.setText(QString("TMDB ID %1 is both a film and a TV show. Which did you mean?").arg(q(id)));
            box.setInformativeText(QString("Film: %1\n\nTV show: %2").arg(describe(c["film"]), describe(c["tv"])));
            auto *filmBtn = box.addButton("Film", QMessageBox::AcceptRole);
            auto *tvBtn = box.addButton("TV Show", QMessageBox::AcceptRole);
            box.addButton("Neither", QMessageBox::RejectRole);
            box.exec();

            auto apiKey = _tmdbApiKey.toStdString();
            if (box.clickedButton() == filmBtn) {
                lookup_film(id.c_str(), apiKey.c_str(), c["skip_special_features"].get<bool>());
            } else if (box.clickedButton() == tvBtn) {
                lookup_tv(id.c_str(), apiKey.c_str(), c["skip_season_0"].get<bool>());
            }
        }
    } catch (...) {}

    try {
        if (m.contains("UnformattedTitles")) {
            int count = m["UnformattedTitles"]["count"].get<int>();
            QSettings settings;
            if (!settings.value("formatDetectionDone", false).toBool() && !_formatPromptShown) {
                _formatPromptShown = true;
                auto answer = QMessageBox::question(this, "Detect formats",
                    QString("%1 identified title(s) have no format (DVD, Blu-ray or 4K).\n\n"
                            "Detect each one's format from its resolution and rename the files to match? "
                            "You won't be asked again.").arg(count));
                if (answer == QMessageBox::Yes) detect_formats();
            }
        }
    } catch (...) {}

    try {
        if (m.contains("FormatDetectionFinished")) {
            int renamed = m["FormatDetectionFinished"]["renamed"].get<int>();
            int skipped = m["FormatDetectionFinished"]["skipped"].get<int>();
            QSettings().setValue("formatDetectionDone", true);
            QString text = QString("Renamed %1 file(s) with a detected format.").arg(renamed);
            if (skipped > 0) {
                text += QString("\n%1 couldn't be detected or renamed (unreadable, or a file with that name already exists) and were left alone.").arg(skipped);
            }
            QMessageBox::information(this, "Detect formats", text);
        }
    } catch (...) {}

    try {
        if (m.contains("CommandCompleted")) {
            auto req = m["CommandCompleted"];
            if (req.contains("ReencodeRequest") || req.contains("ReencodeFilmRequest") || req.contains("MatchScan") || req.contains("BulkMatchScan") || req == "PerformStitch" || req.contains("PortableEncodeRequest") || req.contains("ProcessCuts")) {
                ffmpegActiveCount = std::max(0, ffmpegActiveCount - 1);
                bool encodeFailed = lastFfmpegOutput.starts_with("Error:");
                if (ffmpegActiveCount == 0) {
                    currentEncodingFile = "";
                    if (!encodeFailed) {
                        lastFfmpegOutput = "";
                    }
                }
                _updateFfmpegStatus();

                if (req.contains("ReencodeRequest") || req.contains("ReencodeFilmRequest") || req.contains("PortableEncodeRequest")) {
                    std::string key = req.contains("ReencodeRequest") ? "ReencodeRequest"
                        : req.contains("ReencodeFilmRequest") ? "ReencodeFilmRequest" : "PortableEncodeRequest";
                    auto args = req[key];
                    std::string id = args.is_array() ? args[0].get<std::string>() : args.get<std::string>();

                    auto it = _encodeUploadTargets.find(id);
                    if (it != _encodeUploadTargets.end()) {
                        std::string uploadId = it->second;
                        _encodeUploadTargets.erase(it);
                        if (_rsyncAfterEncode && !uploadId.empty() && !encodeFailed) {
                            auto tvLoc = _embyTvLocation.toStdString();
                            auto movieLoc = _embyMovieLocation.toStdString();
                            rsync_show(uploadId.c_str(), tvLoc.c_str(), movieLoc.c_str());
                            rsyncQueueCount++;
                            _updateRsyncStatus();
                        }
                    }
                }
            }
            if (req.contains("RsyncRequest") || req.contains("RsyncFromNasRequest")) {
                rsyncActiveCount = std::max(0, rsyncActiveCount - 1);
                if (rsyncActiveCount == 0) {
                    currentRsyncFile = "";
                    if (!lastRsyncOutput.starts_with("Error:")) {
                        lastRsyncOutput = "";
                    }
                }
                _updateRsyncStatus();
            }
            if (req.contains("CopyFromUsb") || req.contains("ImportPath")) {
                copyActiveCount = std::max(0, copyActiveCount - 1);
                if (copyActiveCount == 0) {
                    if (!lastCopyOutput.starts_with("Error:")) {
                        lastCopyOutput = "";
                    }
                }
                _updateCopyStatus();
            }
        }
    } catch (...) {}

    try {
        if (m.contains("RsyncOutput")) {
            lastRsyncOutput = m["RsyncOutput"].get<std::string>();
            _updateRsyncStatus();
        }
        if (m.contains("CopyOutput")) {
            lastCopyOutput = m["CopyOutput"].get<std::string>();
            _updateCopyStatus();
        }
    } catch (...) {}

    try {
        if (m.contains("BulkMatchResults")) {
            auto matches = m["BulkMatchResults"]["matches"];
            auto unmatched = m["BulkMatchResults"]["unmatched"];

            // Names of files with no confident match, trimmed so a big folder stays readable.
            QStringList missed;
            for (const auto &name : unmatched) missed << q(name.get<std::string>());
            QString missedText;
            if (!missed.isEmpty()) {
                const int shown = 12;
                missedText = QString("No match for %1 file(s):\n%2").arg(missed.size())
                    .arg(missed.mid(0, shown).join("\n"));
                if (missed.size() > shown) missedText += QString("\n…and %1 more").arg(missed.size() - shown);
            }

            if (matches.empty()) {
                QMessageBox::information(this, "Match Scan Folder", missedText.isEmpty() ? QString("No matches") : missedText);
            } else {
                QDialog dlg(this);
                dlg.setWindowTitle("Match Scan Folder");
                dlg.resize(1280, 640);
                auto layout = new QVBoxLayout(&dlg);
                layout->addWidget(new QLabel(QString("Matched %1 file(s). Each row shows the frame found in the file next to the episode's reference still. Checked files will be renamed to their episode.").arg(matches.size())));

                // Columns: file | video frame | reference still | episode | new name
                auto table = new QTableWidget((int)matches.size(), 5, &dlg);
                table->setHorizontalHeaderLabels({"File", "Video frame", "Reference still", "Episode", "New name"});
                table->setIconSize(QSize(192, 108));
                table->verticalHeader()->hide();
                table->verticalHeader()->setDefaultSectionSize(116);
                table->horizontalHeader()->setSectionResizeMode(QHeaderView::Stretch);
                table->horizontalHeader()->setSectionResizeMode(1, QHeaderView::Fixed);
                table->horizontalHeader()->setSectionResizeMode(2, QHeaderView::Fixed);
                table->setColumnWidth(1, 204);
                table->setColumnWidth(2, 204);
                table->setSelectionMode(QAbstractItemView::NoSelection);
                table->setEditTriggers(QAbstractItemView::NoEditTriggers);
                table->setWordWrap(true);

                auto pictureItem = [](const json &path) {
                    auto item = new QTableWidgetItem();
                    item->setFlags(Qt::ItemIsEnabled);
                    if (!path.is_null()) {
                        QPixmap pixmap(q(path.get<std::string>()));
                        if (!pixmap.isNull()) item->setIcon(QIcon(pixmap));
                    }
                    return item;
                };

                int row = 0;
                for (const auto &match : matches) {
                    auto file = new QTableWidgetItem(q(match["file_name"].get<std::string>()));
                    file->setFlags(Qt::ItemIsEnabled | Qt::ItemIsUserCheckable);
                    file->setCheckState(Qt::Checked);
                    file->setData(Qt::UserRole, q(match["title_id"].get<std::string>()));
                    file->setData(Qt::UserRole + 1, q(match["episode_id"].get<std::string>()));
                    table->setItem(row, 0, file);
                    table->setItem(row, 1, pictureItem(match["frame_path"]));
                    table->setItem(row, 2, pictureItem(match["still_path"]));
                    table->setItem(row, 3, new QTableWidgetItem(q(match["episode"].get<std::string>())));
                    table->setItem(row, 4, new QTableWidgetItem(q(match["new_name"].get<std::string>())));
                    ++row;
                }
                layout->addWidget(table, 1);

                if (!missedText.isEmpty()) {
                    auto missedLabel = new QLabel(missedText);
                    missedLabel->setWordWrap(true);
                    layout->addWidget(missedLabel);
                }

                auto buttons = new QDialogButtonBox(QDialogButtonBox::Ok | QDialogButtonBox::Cancel);
                auto renameBtn = buttons->button(QDialogButtonBox::Ok);
                auto updateRenameBtn = [table, renameBtn]() {
                    int checked = 0;
                    for (int r = 0; r < table->rowCount(); ++r) {
                        if (table->item(r, 0)->checkState() == Qt::Checked) ++checked;
                    }
                    renameBtn->setText(QString("Rename %1 file(s)").arg(checked));
                    renameBtn->setEnabled(checked > 0);
                };
                connect(table, &QTableWidget::itemChanged, &dlg, updateRenameBtn);
                updateRenameBtn();
                connect(buttons, &QDialogButtonBox::accepted, &dlg, &QDialog::accept);
                connect(buttons, &QDialogButtonBox::rejected, &dlg, &QDialog::reject);
                layout->addWidget(buttons);

                if (dlg.exec() == QDialog::Accepted) {
                    for (int r = 0; r < table->rowCount(); ++r) {
                        auto item = table->item(r, 0);
                        if (item->checkState() != Qt::Checked) continue;
                        auto titleId = item->data(Qt::UserRole).toString().toStdString();
                        auto episodeId = item->data(Qt::UserRole + 1).toString().toStdString();
                        map_tv_episode(titleId.c_str(), episodeId.c_str());
                    }
                }
            }
        }
    } catch (...) {}

    try {
        if (m.contains("SetTmdbStill")) {
            auto path = m["SetTmdbStill"]["path"].get<std::string>();
            QPixmap pixmap(q(path));
            if (!pixmap.isNull()) {
                if (pixmap.width() > 0) {
                    ui->metadataStill->setPixmap(pixmap.scaled(ui->metadataStill->maximumSize(), Qt::KeepAspectRatio, Qt::SmoothTransformation));
                }
            }
        }
    } catch (...) {}

    try {
        if (m.contains("SetMetadata")) {
            auto metadata = m["SetMetadata"]["metadata"];
            ui->metadataTitle->setText(q(metadata["title"].get<std::string>()));
            ui->metadataOverview->setText(q(metadata["overview"].get<std::string>()));
            
            std::string lang = metadata["language"].get<std::string>();
            ui->metadataLanguage->setText(lang.empty() ? "" : QString("Language: %1").arg(q(lang)));
            
            std::string date = metadata["release_date"].get<std::string>();
            ui->metadataDate->setText(date.empty() ? "" : QString("Release Date: %1").arg(q(date)));
            
            std::string runtime = metadata["runtime"].get<std::string>();
            ui->metadataRuntime->setText(runtime.empty() ? "" : QString("Runtime: %1").arg(q(runtime)));
        }
    } catch (...) {}

    try {
        if (m.contains("SetMkvTracks")) {
            auto tracks = m["SetMkvTracks"]["tracks"];
            ui->tracksGroup->setVisible(!tracks.empty());

            // Clear existing tracks first
            QLayoutItem *item;
            while ((item = ui->tracksLayout->takeAt(0)) != nullptr) {
                if (item->widget()) delete item->widget();
                delete item;
            }

            for (const auto& track : tracks) {
                int id = track["id"].get<int>();
                std::string type = track["type_"].get<std::string>();
                std::string codec = track["codec"].get<std::string>();
                std::string lang = track["language"].get<std::string>();
                std::string name = track["name"].is_null() ? "" : track["name"].get<std::string>();
                std::string profile = track["profile"].is_null() ? "" : track["profile"].get<std::string>();
                std::string bitrate = track["bitrate"].is_null() ? "" : track["bitrate"].get<std::string>();

                QString text = QString("[%1] %2 (%3) - %4")
                    .arg(id)
                    .arg(q(type))
                    .arg(q(codec))
                    .arg(q(lang));

                if (!profile.empty()) {
                    text += QString(" (%1)").arg(q(profile));
                }

                if (!bitrate.empty()) {
                    text += QString(" @ %1").arg(q(bitrate));
                }

                if (!name.empty()) {
                    text += QString(" - %1").arg(q(name));
                }

                QStringList flags;
                if (track["is_default"].get<bool>()) flags << "default";
                if (track["is_forced"].get<bool>()) flags << "forced";
                if (track["is_hearing_impaired"].get<bool>()) flags << "HI";
                if (track["is_commentary"].get<bool>()) flags << "commentary";

                if (!flags.isEmpty()) {
                    text += QString(" [%1]").arg(flags.join(", "));
                }

                QLabel *label = new QLabel(text);
                label->setWordWrap(true);
                ui->tracksLayout->addWidget(label);
            }
        }
    } catch (...) {}

    try {
        if (m.contains("AddTreeItem")) {
            auto tree = m["AddTreeItem"]["tree"].get<std::string>();
            auto &item = m["AddTreeItem"]["item"];
            auto id = item["id"].get<std::string>();
            auto parentId = item["parent_id"].is_null() ? "" : item.value("parent_id", "");
            auto parentText = item["parent_text"].get<std::string>();

            _addTreeItem(tree, id, parentId, parentText, item);
        }
    } catch (...) {}

    try {
        if (m.contains("ChangeTreeItem")) {
            auto tree = m["ChangeTreeItem"]["tree"].get<std::string>();
            auto id = m["ChangeTreeItem"]["id"].get<std::string>();
            auto &update = m["ChangeTreeItem"]["change"]["Update"];
            auto status = update["status"].get<std::string>();

            _updateTreeItem(tree, id, status);
        }
    } catch (...) {}

    try {
        auto tree = m["SelectTreeItem"]["tree"].get<std::string>();
        auto id = m["SelectTreeItem"]["id"].get<std::string>();

        _selectTreeItem(tree, id);
    } catch (...) {}

    try {
        if (m.contains("SeekPlayer")) {
            auto pos = m["SeekPlayer"]["position_ms"].get<int>();
            _mRequestedPlayerPosition = pos;
            player->setPosition(pos);
        }
    } catch (...) {}

    try {
        auto tree = m["RemoveTreeItemById"]["tree"].get<std::string>();
        auto id = m["RemoveTreeItemById"]["id"].get<std::string>();

        _removeTreeItemById(tree, id);
    } catch (...) {}

    try {
        if (m.contains("SetStitchList")) {
            auto files = m["SetStitchList"]["files"].get<std::vector<std::string>>();
            ui->stitchList->blockSignals(true);
            ui->stitchList->clear();
            for (const auto& file : files) {
                ui->stitchList->addItem(q(file));
            }
            ui->stitchList->blockSignals(false);
            ui->stitchGroup->setVisible(!files.empty());
        }
    } catch (...) {}

    try {
        if (m.contains("CutSessionStarted")) {
            auto chaptersMsVec = m["CutSessionStarted"]["chapters_ms"].get<std::vector<qint64>>();
            _mCutModeActive = true;
            ui->cutBtn->show();
            ui->cutGroup->show();
            QVector<qint64> chapters(chaptersMsVec.begin(), chaptersMsVec.end());
            ui->videoSeek->setChapterMarksMs(chapters);
        }
    } catch (...) {}

    try {
        if (m.contains("SetCutSegments")) {
            auto segments = m["SetCutSegments"]["segments"];
            ui->cutSegmentsTable->setRowCount(0);
            QVector<qint64> cutPoints;
            int n = (int)segments.size();
            for (int i = 0; i < n; ++i) {
                auto seg = segments[i];
                qint64 startMs = seg["start_ms"].get<qint64>();
                qint64 endMs = seg["end_ms"].get<qint64>();
                qint64 lenMs = seg["length_ms"].get<qint64>();
                std::string label = seg["assigned_label"].is_null() ? "" : seg["assigned_label"].get<std::string>();

                int row = ui->cutSegmentsTable->rowCount();
                ui->cutSegmentsTable->insertRow(row);
                ui->cutSegmentsTable->setItem(row, 0, new QTableWidgetItem(_formatPositionMs(startMs)));
                ui->cutSegmentsTable->setItem(row, 1, new QTableWidgetItem(_formatPositionMs(endMs)));
                ui->cutSegmentsTable->setItem(row, 2, new QTableWidgetItem(_formatPositionMs(lenMs)));
                ui->cutSegmentsTable->setItem(row, 3, new QTableWidgetItem(q(label)));

                if (i < n - 1) cutPoints.append(endMs);
            }
            ui->videoSeek->setCutPointMarksMs(cutPoints);
        }
    } catch (...) {}

    try {
        auto garbageSize = m["ChangeGarbageSize"]["size"].get<std::uint64_t>();
        _changeGarbageSize(garbageSize);
    } catch (...) {}

    try {
        if (m.contains("ShowError")) {
            auto message = m["ShowError"]["message"].get<std::string>();
            QMessageBox::warning(this, "Can't do that", q(message));
        }
    } catch (...) {}

    try {
        if (m.contains("FfmpegOutput")) {
            lastFfmpegOutput = m["FfmpegOutput"].get<std::string>();
            _updateFfmpegStatus();
        }
    } catch (...) {}

    try {
        if (m.contains("CutSegmentStarted")) {
            auto index = m["CutSegmentStarted"]["index"].get<int>();
            auto total = m["CutSegmentStarted"]["total"].get<int>();
            currentEncodingFile = std::format("Cut Operation (segment {}/{})", index, total);
            lastFfmpegOutput = "";
            _updateFfmpegStatus();
        }
    } catch (...) {}

    try {
        if (m.contains("CutUploadTargets")) {
            auto ids = m["CutUploadTargets"]["ids"].get<std::vector<std::string>>();
            if (_rsyncAfterEncode && !ids.empty()) {
                auto tvLoc = _embyTvLocation.toStdString();
                auto movieLoc = _embyMovieLocation.toStdString();
                for (auto& id : ids) {
                    rsync_show(id.c_str(), tvLoc.c_str(), movieLoc.c_str());
                    rsyncQueueCount++;
                }
                _updateRsyncStatus();
            }
        }
    } catch (...) {}
}

void callback_wrapper(void* ptr, const char* message) {
    std::string msg(message);
    if (auto* client = static_cast<MainWindow*>(ptr)) {
        QMetaObject::invokeMethod(client, "processMessage", Qt::QueuedConnection, Q_ARG(std::string, msg));
    }
}
