use iron::orm::migrations::SchemaOp;

/// Name the operation when it can destroy data. Additive operations pass.
pub(crate) fn destructive_operation(operation: &SchemaOp) -> Option<String> {
    match operation {
        SchemaOp::DropTable(table) => Some(format!("drop_table({table})")),
        SchemaOp::RemoveColumn { table, column } => {
            Some(format!("remove_column({table}.{column})"))
        }
        SchemaOp::ChangeColumn { table, column, .. } => {
            Some(format!("change_column({table}.{column})"))
        }
        SchemaOp::CreateTable(_) | SchemaOp::AddColumn { .. } | SchemaOp::AddIndex { .. } => None,
        SchemaOp::RenameColumn { .. } | SchemaOp::RemoveIndex { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::destructive_operation;
    use iron::orm::migrations::SchemaOp;

    #[test]
    fn destructive_migration_operations_are_named() {
        assert_eq!(
            destructive_operation(&SchemaOp::DropTable("posts".to_string())).as_deref(),
            Some("drop_table(posts)")
        );
        assert_eq!(
            destructive_operation(&SchemaOp::RemoveColumn {
                table: "posts".to_string(),
                column: "slug".to_string(),
            })
            .as_deref(),
            Some("remove_column(posts.slug)")
        );
        assert_eq!(
            destructive_operation(&SchemaOp::RemoveIndex {
                table: "posts".to_string(),
                name: "index_posts_on_slug".to_string(),
            }),
            None
        );
    }
}
