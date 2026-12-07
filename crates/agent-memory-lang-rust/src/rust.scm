(function_item name: (_) @name) @symbol.function
(function_signature_item name: (_) @name) @symbol.method
(struct_item name: (_) @name) @symbol.struct
(enum_item name: (_) @name) @symbol.enum
(trait_item name: (_) @name) @symbol.trait
(mod_item name: (_) @name) @symbol.module
(impl_item type: (_) @name) @symbol.impl
(type_item name: (_) @name) @symbol.type
(field_declaration name: (_) @name) @symbol.field
(macro_definition name: (_) @name) @symbol.macro
(const_item name: (_) @name) @symbol.constant
(static_item name: (_) @name) @symbol.constant
(line_comment (doc_comment)) @doc
(block_comment (doc_comment)) @doc
(if_expression) @span.guard
(match_arm) @span.match-arm
(return_expression) @span.return
(try_expression) @span.error
