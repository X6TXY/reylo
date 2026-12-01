select r.*, l.kind as local_kind, l.tags as local_tags from items l cross join reylo_oracle_labels_app.items r
