-- golden deploy;
-- Manual review: rename dbo.Product.IX_Title -> Products.IX_Title;
-- Manual review: rename dbo.Product.PK_Product -> Products.PK_Product;
EXEC sp_rename N'[dbo].[Product]', N'Products';