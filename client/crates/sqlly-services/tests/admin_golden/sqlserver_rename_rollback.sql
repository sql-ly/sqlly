-- golden rollback;
EXEC sp_rename N'[dbo].[Products]', N'Product';;
-- Manual review: rename dbo.Products.PK_Product -> Product.PK_Product;
-- Manual review: rename dbo.Products.IX_Title -> Product.IX_Title