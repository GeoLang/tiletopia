# TileTopia reference

[Project overview](../README.md)

[![CI](https://github.com/GeoLang/tiletopia/actions/workflows/ci.yml/badge.svg)](https://github.com/GeoLang/tiletopia/actions)
[![License: AGPL-3.0](https://img.shields.io/badge/License-AGPL--3.0-blue.svg)](../LICENSE)

**Self-hosted 3D Tiles server, an open-source alternative to Cesium Ion.**

TileTopia tiles point clouds, meshes, IFC and vector files into OGC 3D Tiles 1.1 and serves them to CesiumJS or any other 3D Tiles client. It also serves quantized-mesh terrain from a DEM or a prebuilt bundle, and hosts CZML, KML and GeoJSON documents as uploaded. Point clouds, meshes, IFC and vector files go through this repository's own tilers. mago-3d-tiler takes extruded polygons and KML that places models. Tiles from an IFC carry each element's GlobalId as the `asset_id` feature property, so a client that picks a tile feature reads the id back.

**Website:** https://geolang.github.io/tiletopia

---

## Features

### Tiling

- OGC 3D Tiles 1.1 point-cloud tiles (glTF points in `.glb`, with `Intensity` and `Classification` for styles) from an octree with geometric-error LOD, built in parallel with Rayon
- Mesh tiles as `.glb`, with lower LODs from meshopt simplification per source mesh. Source meshes stay whole in one tile unless they exceed the tile's triangle budget, and geometry repeated within a tile is written once through `EXT_mesh_gpu_instancing` with `EXT_instance_features` ids. Geometry is compressed with `EXT_meshopt_compression` or `KHR_draco_mesh_compression`, and textures can be written as KTX2 through `KHR_texture_basisu`
- 3D Gaussian splat tiles as `.glb` from a 3DGS training PLY, a compressed PLY or an SPZ, with `KHR_gaussian_splatting` and SPZ compression through `KHR_gaussian_splatting_compression_spz_2`, see [Gaussian splats](#gaussian-splats)

The job queue tiles point clouds (LAS, LAZ, E57, PLY) and meshes (glTF, GLB, OBJ, FBX, DAE, DXF, DWG, CityGML, IFC, IFCZIP, LandXML) with the native tiler, whatever `TILETOPIA_MAGO_JAR` is set to. The readers carry UVs, diffuse textures and diffuse colours through to the tile GLBs, and a tile holding part of a textured mesh carries the crop of the texture its triangles reach. A mesh with a texture the readers cannot find or decode tiles untextured, and so does one naming a texture outside its directory, unless a file of that name sits beside the mesh. An OBJ `mtllib` outside the OBJ's directory is not read, so the model tiles without those materials. A `.gltf` naming a buffer or image outside its directory fails.

A point cloud is placed by the CRS in its LAS WKT or GeoKey record, and `tiletopia tile` also reads the WKT in a `.prj` file beside the input. A WKT that cannot be read fails the job with the reason, unless the upload has a `crs`. A WKT of a local system, `LOCAL_CS` or `ENGCRS`, counts as no CRS. When the file carries none of these, the upload's `crs` field or `tiletopia tile --crs` names the source CRS. The field takes an EPSG code, such as `EPSG:32632` or `32632`, two joined ones such as `EPSG:25832+7837`, WKT, or a PROJ string that starts with `+`, and the command an EPSG code. When the CRS has no heights, the vertical GeoKeys of a LAS file give their unit and datum. Without those, heights with map coordinates are taken as above sea level, EGM2008, in the unit of the coordinates, so in feet for `EPSG:2992`. Heights with longitude and latitude are taken as ellipsoidal metres. The upload field `height_reference` replaces the datum and keeps the unit: `wgs84` for heights above the ellipsoid, `mean_sea_level` for EGM2008. A geographic 3D or compound CRS, such as `EPSG:4979` or `EPSG:7415`, converts its heights through projicio. Heights above a geoid are taken as ellipsoidal, converted to metres, as cs2cs does without the grid, unless its [geoid grid](#geoid-grids) is there, and the job names the missing grid in `error`. A point cloud with no CRS from any of these stands at the upload's `longitude`, `latitude` and `height`, in metres east, north and up of them, and fails its job without them. A cloud that has a CRS ignores them. One whose coordinates are already geocentric metres takes `EPSG:4978`.

A point cloud job takes at most 41,297,762 LAS or LAZ points, or 18,512,790 E57 or PLY points. That is 26 bytes a point, or 58 for E57 and PLY, in the 1024 MiB one job gets at most by default, and more with a larger [`TILETOPIA_MEMORY_LIMIT_MIB`](#tiling-jobs). A larger cloud fails before its points are read, naming its count. `tiletopia tile` has no such limit. A LAS or LAZ file with an extended record that goes past the end of the file is refused at the upload with 400.

A mesh is placed by the upload's `longitude` and `latitude`, and one without them fails naming them. An IFC without them is placed by its `IfcMapConversion` or `ePSet_MapConversion` when the target CRS has an EPSG code or a WKT definition, and otherwise by the `IfcSite` reference coordinates. An IFC with none of these fails. Map coordinates are in the CRS's `MapUnit`, or the project length unit when it has none, and they are converted to the unit of the target CRS, feet included. `RefElevation` is in the project length unit. `OrthogonalHeight` goes through projicio with the map coordinates. With a compound map CRS such as `EPSG:7415` it is first converted to the unit of the vertical CRS. Without the [geoid grid](#geoid-grids) of that CRS the placed height equals `OrthogonalHeight` in metres, taken as ellipsoidal, and the job names the grid in `error`. A 2D map CRS takes `OrthogonalHeight` as ellipsoidal, and `RefElevation` is always taken as ellipsoidal. The job fails naming the reason, and does not fall back to the site, when a map conversion's CRS cannot be read or is not projected. Upload coordinates avoid that failure. An `IfcMapConversionScaled` factor that differs from 1 by more than 0.1 percent resizes the model along its axis, whatever places the model. The job fails naming the factors when one is negative, or when `Scale` does not convert the project unit to the map unit, with or without upload coordinates. A WKT definition past 1 MiB or nested past 16 levels fails the job when it places the model, and it is left out of the rotation with upload coordinates. The job also fails when the meshes of one IFC element pass the job's memory budget. A model past it is tiled in batches. An IFC's x axis is turned to the map conversion's rotation plus the grid convergence, or to its `TrueNorth`, including when the upload places the model without a `rotation`. A mesh other than an IFC may name `crs` as an EPSG code, WKT or a PROJ string, instead of longitude and latitude. Its vertices are easting, northing and ellipsoidal height in that CRS, or the height of its vertical CRS when it is compound, with up taken from the format: z in a DXF, DWG, GML or LandXML, y in a glTF or OBJ, and the file's own up axis in an FBX or COLLADA. So a glTF or OBJ vertex is easting, height and minus northing. The job reprojects them through projicio into one east-north-up frame, the same placement a photogrammetry mesh gets, and writes the glTF z-up. A `crs` that is none of these fails the job naming it. An IFC upload that names `crs` answers 400, because an IFC is placed by its map conversion or by longitude and latitude.

An IFC placed by a map conversion to a projected CRS is tiled in one flat east-north-up frame at the conversion origin, turned as above, while that frame is within half the placement tolerance of each corner of the model's bounding box. The tolerance is 0.1 m or 0.1 percent of the corner's distance from the origin, whichever is larger. Earth's curvature, d²/2R, reaches half of 0.1 percent at 6.4 km from the origin, and with UTM's central scale of 0.9996 the limit is about 3.8 km. A larger model has each vertex taken through the map conversion's eastings, northings, rotation and height into the map CRS, through projicio to longitude and latitude, and to ECEF, and is written in the unturned east-north-up frame at the origin. Its normals turn with the vertices, and its element store locations come from the same vertices. Both paths leave `Scale` out, and the per-vertex path reads a local metre as a metre of the map grid. A model in a geographic map CRS is always tiled in the flat frame.

An IFC's walls and slabs are cut by their `IfcOpeningElement`s, and the openings, `IfcSpace`s and `IfcSpatialZone`s are not tiled. An `IfcSite` with a body is. A finished job whose IFC lost geometry reports the count and the first five reasons in `error`, with `status` still `done`. A `.ifczip` upload unpacks to the single `.ifc` inside, under the limits of an Ion zip upload, and any other number of `.ifc` files answers 400.

A `.rvt` upload of up to 50 MB, saved by Revit 2018 to 2027, is for viewing. The tiling job converts it to an IFC with [rvt-rs](https://github.com/DrunkOnJava/rvt-rs), stores that in place of the `.rvt`, and tiles it like an uploaded IFC, with Revit's GlobalIds. A larger file, a damaged one and one of another release answer 400. When shapes could not be read, the job's `error` has the number of elements drawn as boxes. Linked files, the site position in the file and families (`.rfa`) are not read, so the upload needs `longitude` and `latitude`.

Some walls and doors of a converted model can be tens of centimetres off, most often in files of Revit 2018 to 2022, so what needs exact shapes answers 409 `CONVERTED_MODEL`: quantities and their CSVs, carbon factors with their volumes, an element's volume, clash runs with the model on either side, IDS checks, DXF, drawings, element and property edits, and a comparison with a version that came from an IFC. The model has no base quantities. Uploading Revit's IFC export as the next version of the model lifts this. `converted_from` on `/api/v1/assets/{id}`, `convertedFrom` in `tileset-revisions` and `GET /v1/assets/{id}/elements/source` are `revit`, `navisworks` or `dgn` for a converted model, and null for others.

A `.dgn` upload of up to 50 MB, V7 or V8, is for viewing too. The tiling job reads its default model, with the models of the same file attached to it, through [our copy](https://github.com/GeoLang/microstation-dll) of OpenAEC's reader (LGPL-3.0), and writes an IFC, which is stored in place of the upload. Each element with a solid, a surface or a mesh is an `IfcBuildingElementProxy` in its colour, with its level, cell name and element id in the property set `DGN`. Its GlobalId comes from the element id, so it is the same in the next version. V7 files have no element ids, there it comes from the element's place in the file. `longitude` and `latitude` place the origin of the file. A file with map coordinates needs `crs` in their place, and one whose elements are all more than 10 km from the origin fails without it. The job's `error` has the number of lines, texts and dimensions left out, the parts that could not be read, such as the terrain of OpenRoads, and the names of attached files, which are not read. Requests that are refused for a Revit model are refused for this one too.

A new version of a model that `POST /api/v1/assets` gets without a place takes the `longitude` and `latitude` of the version in `base_asset_id`, also when the new file has a site position. A `crs` is taken over by the formats that accept one, so not by an IFC, Revit or Navisworks file. When the earlier version had neither, the position in the new file is used.

A `.nwc` or `.nwd` upload of up to 50 MB is for viewing too, when `TILETOPIA_NAVISWORKS_CONVERTER` is set. The program in `converters/navisworks` reads it with [NwcIO](https://github.com/IOExtend/NwcIO) (MIT) and writes an IFC, which is stored in place of the upload and tiled like any other. Elements keep their IFC GlobalIds or Revit GUIDs, storeys, properties and colours. The levels of a Revit export are its storeys, with their elevation. An element without an id gets one from its place in the tree, so it stays the same in a renamed file and changes when the tree above it does. Its class comes from a tab such as `IFCWALLTYPE`, from `Pset_WallCommon` or from its Revit category, and is otherwise `IfcBuildingElementProxy`. The models of a `.nwd` that repeat a site, building or storey share it, and an element that a second model repeats gets a new id. `elements/source` answers the viewpoints saved in the file.

A `.nwc` made from an IFC does not name its length unit, so it needs the `units` field with `inches`, `feet`, `yards`, `millimetres`, `centimetres` or `metres`. Without it, with a unit that contradicts the file, or with a file that NwcIO cannot read completely, the upload answers 400. The conversion takes 60 bytes of memory for each byte of the file, so a file that needs more than one job gets answers 400 with the size this server takes: 17 MB by default, 50 MB with a [`TILETOPIA_MEMORY_LIMIT_MIB`](#tiling-jobs) of 4096. A site position in the file places the model, otherwise the upload needs `longitude` and `latitude`. Lines and points are left out, and the job's `error` has their number. Viewpoints, clash results and TimeLiner tasks are not read. The requests that a Revit model refuses are refused here too, because the file has surfaces and no solids. Uploading an IFC of the model as the next version lifts this.

IFC tiles carry CAD edges through `EXT_mesh_primitive_edge_visibility` with every `mesh_compression`. Vertices are welded by position within each element. An edge with one triangle, more than two, or a fold of 30° or more is a hard edge. A fold between 1° and 30° is a silhouette edge with both face normals, and a smaller fold is hidden. The edge values follow the triangle corner order, which the meshopt `TRIANGLES` codec rotates and Draco's EdgeBreaker reorders. So a primitive with edges stores its indices with the meshopt `INDICES` codec or Draco sequential connectivity, which take more bytes per triangle than `TRIANGLES` and EdgeBreaker. Repeated elements are written as ordinary triangles when the tile carries edges. CesiumJS 1.147 draws `EXT_mesh_primitive_edge_visibility` in the mesh frame and leaves out the instance transforms, so a GPU instance would show its edges on the prototype instead of on each copy. An element split across tiles gets a hard edge along the split.

Vector files are GeoJSON (`.geojson`, `.json`), TopoJSON, GeoPackage, KML, KMZ, and a zip of shapefiles or Esri file geodatabases. The native tiler writes their points, lines and polygons as vector 3D Tiles, the encoding CesiumJS 1.142 and later draws: glTF points, line strips with `KHR_mesh_primitive_restart` and triangles with `EXT_mesh_polygon`, marked with `3DTILES_content_gltf_vector` in the tileset. Those three extensions are drafts. An older CesiumJS draws the points and the polygon triangles, and refuses a tile that holds more than one line.

- Each layer is one glTF node with the layer's name: a feature class, a GeoPackage table, a KML folder, or the file itself. Every attribute is a property of the feature, and so is the `id` of a GeoJSON feature. A number is `FLOAT64`, and a null number is `noData`. A property with a whole number past 9,007,199,254,740,991 is text on every feature of its layer, because `FLOAT64` would change its digits and a CesiumJS style cannot compare `INT64`. A null string reads as an empty string. A property id has only ASCII letters, digits and underscores, so `Größe` has the id `Gr__e`, and its `name` keeps the original.
- Every feature is in one tile. The largest are in the root, and the rest go to the quarter they are centred in once a tile has 5,000 features or 30,000 vertices.
- Features lie on the ellipsoid. Heights in the file are not read. `Cesium3DTileset.fromUrl(url, { scene, heightReference: Cesium.HeightReference.CLAMP_TO_TERRAIN })` drapes lines and polygons over terrain from CesiumJS 1.145. A polygon hundreds of kilometres wide is made of flat triangles that pass below the globe, so it needs that option too.
- A shapefile is placed by its `.prj`, a geodatabase or GeoPackage by the CRS each layer names, and a GeoJSON by its `crs` member, or else as longitude and latitude. The `crs` field names the CRS of a file with none, and it overrides a GeoJSON's.
- A finished job names in `error` the features with no geometry and the geodatabase layers it could not read, such as a multipatch.
- A KML's styles, network links and overlays are not tiled. Hosting the file keeps them.
- The files of one job are read whole, together, into the job's share of memory, 1,073,741,825 bytes at most by default, and more than that fails the job naming the estimate. A larger [`TILETOPIA_MEMORY_LIMIT_MIB`](#tiling-jobs) raises it. Each attribute of each feature counts 300 bytes in a shapefile, geodatabase or GeoPackage, and each byte of the `.shp`, geodatabase or GeoPackage counts 6. That is about 345,000 features of 10 attributes. GeoJSON counts 8 per byte, 134 MB at the default, and unpacked KML 15 per byte, 71.6 MB.

[mago-3d-tiler](https://github.com/Gaia3D/mago-3d-tiler) (MPL-2.0), which the Docker image bundles with a JRE 21, takes two kinds of vector file: a GeoJSON, TopoJSON or GeoPackage with a polygon that has a numeric `height` attribute, which it extrudes, and a KML or KMZ with a `<Model>`. Without the jar those fail naming `TILETOPIA_MAGO_JAR`.

A TopoJSON is decoded to GeoJSON first, following the [TopoJSON specification](https://github.com/topojson/topojson-specification): quantized arcs are delta-decoded through the `transform`, shared arcs are stitched into each line and ring, and each member of a top-level GeometryCollection becomes one feature carrying its `id` and `properties`. The file is decoded in memory, so a TopoJSON over 29,826,161 bytes fails the job naming the size.

A DAE must be COLLADA 1.4.1, read with its scene node transforms, `up_axis` and `unit`, one mesh per instanced `<triangles>` or `<polylist>`. A texture is read from `<data>` in the file or from a file beside it, so an upload of the `.dae` alone keeps only embedded textures. These fail naming the reason: COLLADA 1.5, `<polygons>`, `<linestrips>`, `<trifans>`, `<tristrips>`, cube, volume and planar surfaces, and `<skew>`. Skinned and morphed geometry is skipped with a warning, and a job whose scene holds nothing else fails as having no geometry. `<unit>` and `<up_axis>` are read from the document's top `<asset>` only. Every mesh has its own copy of its texture, and a scene fails when those copies plus 100 bytes a vertex add up past a third of the 1 GiB task.

A DXF is read as text or as binary DXF, R12 and later. Its 3DFACE, polyface and polygon mesh POLYLINE and MESH entities are tiled, in model space and inside the blocks an INSERT places, with the INSERT's insertion point, scale, rotation, extrusion direction, row and column array and nesting. `$INSUNITS` sets the unit. A DXF upload takes an optional `units` field, one of the `$INSUNITS` unit names: `inches`, `feet`, `miles`, `millimetres`, `centimetres`, `metres`, `kilometres`, `microinches`, `mils`, `yards`, `angstroms`, `nanometres`, `micrometres`, `decimetres`, `decametres`, `hectometres`, `gigametres`, `astronomical-units`, `light-years`, `parsecs` or `us-survey-feet`. The field names the unit of a drawing whose `$INSUNITS` is missing or 0, and such a drawing without it answers 400. A field that disagrees with a nonzero `$INSUNITS` answers 400, and so do a name off that list and the field on any upload but a DXF or DWG. The job stores the field and a scheduled re-tile reuses it. With a `crs`, the coordinates are converted from the drawing's unit to the unit of the CRS. `feet` is the international foot, so a drawing in US survey feet whose `$INSUNITS` says feet lands 1.2 m off at 2,000,000 feet.

A DWG tiles like the same drawing as DXF, with the same features, properties, `units` field and failures. Versions AC1015 (AutoCAD 2000) to AC1032 (AutoCAD 2018 and later) are read, and an older one answers 400 naming its version. So does a DWG with a password. A DWG has no number for an anonymous block, so the `block` of its features, such as `*U7`, ends in the block's place in the DWG's block table, and a DXF saved in another session can have another number. A DWG is unpacked in memory. One that may unpack past a third of 1 GiB answers 400, and one that passes the job's memory budget with its surfaces fails the job. An entity that cannot be decoded fails the job naming its handle.

A LandXML is an `.xml` or `.landxml` upload. Each TIN surface is one element, whose id is the surface's `name`. Points are northing, easting and elevation, all three in the `linearUnit` of `Units`. `elevationUnit` is not used, because the schema has it for elevation attributes. Faces with `i="1"` are left out. A surface without a visible TIN face, such as one with only contours or of type `grid`, is left out and named in the job's `error`. The job fails naming the problem on a missing or unknown unit, on two surfaces with one name, on a point or face that cannot be read, and on a file without a TIN surface. The upload's `crs` places the file, then its `longitude` and `latitude`, then the file's `epsgCode`, then its `ogcWktCode`. A file with none of them fails. A CRS must be projected, and coordinates are converted from the file's unit to the unit of the CRS. With `longitude` and `latitude`, the file's coordinates are metres from that place, which is wrong for a file with map coordinates. Elevations follow the height rule of `crs` above. When the file has a `verticalDatum` or `verticalCoordinateSystemName` and the CRS that places it has no heights, the job's `error` names that datum and the elevations are taken as heights above the ellipsoid. An upload with a compound `crs`, such as `EPSG:25832+7837`, converts them if the server has the [geoid grid](#geoid-grids) of that CRS. Without the grid they stay ellipsoidal and the job names the grid in `error`. The Docker image has no grid for EPSG:7837. Alignments and other LandXML content are not read.

A LINE, LWPOLYLINE, 2D POLYLINE, CIRCLE, ARC, SOLID or TRACE with a thickness is extruded by it along its extrusion direction. CIRCLE, SOLID and TRACE have top and bottom faces, and the others are walls with no caps, as AutoCAD draws them. Arcs and bulges are drawn in steps of 4 degrees or less. A polyline with a width is extruded along its centre line, without the width, with a warning that counts them.

A feature has its entity's colour: true colour, colour index in AutoCAD's palette, `BYLAYER` or `BYBLOCK`, with the entity's or the layer's transparency. Entities of a block on layer 0 take the layer of the INSERT. Entities on a layer that is off or frozen, invisible entities and paper space entities are left out. Freezing an INSERT's layer leaves out its whole block, and turning it off leaves out the block's layer 0 entities. The colours of single polyface faces are not read.

A 3DSOLID, BODY, REGION, SURFACE or other surface entity has its shape as ACIS data: SAT text, or SAB in files saved as AutoCAD 2013 or later. Its faces on planes, cylinders, cones, spheres, tori and stored splines are drawn with normals. Triangles are about 1/2000 of the solid's diagonal or less from the true surface, and a circle has at least 24 sides. Neighbouring faces have the same points along their common edge, so a closed solid has no cracks. A face with a colour of its own keeps it, and a solid is then one feature per colour, each with the solid's handle.

A face that cannot be drawn is left out, and the finished job names the solid, the number of missing faces and the first reason in `error`. The job fails when nothing else is drawn. Left out are sweeps, variable blends and helices the file stores without a spline, faces whose edges are not on their surface, faces that need more than 100,000 vertices, and solids with damaged or no ACIS data. Two curved faces closer together than the drawn distance can cross each other in the tiles.

Each entity is one feature, with the string properties `layer`, `handle`, `entity_type` and, inside an INSERT, `block` in `EXT_structural_metadata`. `getProperty('layer')` on a picked `Cesium3DTileFeature` returns the layer. `handle` is the handle of the entity inside its block, so every INSERT of the block repeats it. The 3DFACEs of one layer, colour and block are one feature, which has no `handle` when it has more than one face. Materials are double sided.

Entities with no surface, such as TEXT, HATCH and a LINE with no thickness, are skipped with a warning that counts them. A MESH is tiled as its control mesh, unsmoothed. These fail the job naming the reason: a drawing with nothing 3D drawn in model space, a smoothed polygon mesh, and a drawn INSERT of a block the file does not define. A drawing also fails when its stored surfaces plus the features its INSERTs place pass a third of the 1 GiB task, at 104 bytes a vertex and about 1.3 KB a feature. The tiles are untextured.

A CityGML file is read as polygons with their holes, and each `cityObjectMember` is tiled at its highest level of detail. A `BuildingPart`, `BridgePart` or `TunnelPart` is tiled at its highest level whatever the rest of its building has, and so is each object in a `featureMembers`.

It is placed by the upload's `crs`, or else its `longitude` and `latitude`, or else the first `srsName` in the file. `srsName` is read when it has an EPSG code, as a short name, an OGC URN or an OGC URL, or one of the AdV names `ETRS89_UTM31` to `ETRS89_UTM33`. Of a compound name the horizontal CRS is used, and heights are taken as ellipsoidal. A geographic CRS in a URN or URL has latitude first. Implicit geometry is placed by its matrix and reference point.

`X3DMaterial` colours and `ParameterizedTexture` images are read, of appearances with no theme and of the first theme in the file. `GeoreferencedTexture` and `TexCoordGen` are not. The images of one upload count against the memory of its job.

A CZML upload is not tiled. It must be a JSON array whose first packet has id `document` and a `version` of the form `1.<minor>`, the rule CesiumJS's `CzmlDataSource` applies, and anything else answers 400. The asset is `ready` at once and the file is served unchanged as `application/json` at `/api/v1/assets/{id}/czml`, with no token. Files a CZML names by relative URL are not hosted.

A KML or GeoJSON is hosted instead of tiled when the upload sends `asset_type`: `kml` for a `.kml` or `.kmz`, `geojson` for a `.geojson`, `.json` or `.topojson`. The file is served unchanged at `/api/v1/assets/{id}/documents/doc.kml`, `doc.kmz` or `doc.geojson`, behind the same key as tiles. Files uploaded beside it through Ion's upload flow, such as icons and COLLADA models, are served under the same directory, so relative links in a KML resolve. A KML must be whole XML with a `kml` root and a GeoJSON one JSON object of a GeoJSON or TopoJSON type, and anything else answers 400.

An upload whose extension is not on the list answers 400. A `.shp`, `.flt` or `.gdb` alone answers 400, since each is read with other files: upload them as one zip. A zip is taken as that raster when it holds one, else as its shapefiles and geodatabases, and as a photo set otherwise. DEM rasters (tif, tiff, hgt, dt0, dt1, dt2, asc, flt, img) are tiled to a quantized-mesh bundle, see [Terrain sources](#terrain-sources). Georeferenced GeoTIFF, COG, JPEG, PNG and JPEG 2000 images serve XYZ tiles, see [Imagery tiles](#imagery-tiles).

A mesh upload takes optional `longitude` and `latitude` fields beside the file, and a vector upload with them answers 400. `height` is optional with them, in metres above the WGS84 ellipsoid, 0 without it, and it applies to splat captures, point clouds with no CRS and voxel grids in metres too. An `ifc` or `ifczip` also takes `rotation` with them, in degrees counter-clockwise from east to the x axis of the model, in place of the rotation in the file. A new version sent without a place has the place, height and rotation of the earlier one. A vector file takes `crs`, and so does a mesh other than an IFC, which then takes no longitude or latitude. A point cloud or DEM upload takes `crs`, and a Gaussian splat capture takes `longitude` and `latitude`. One of longitude and latitude without the other is refused. A mesh upload also takes `texture_compression`, `none` by default. With `ktx2`, the native tiler writes each tile's diffuse texture as a KTX2 file with ETC1S and BasisLZ, declared through `KHR_texture_basisu` with no PNG or JPEG fallback, scaled up to the next multiple of 4 pixels and carrying a full mip pyramid. Any other value answers 400, and so does `ktx2` on a file the native tiler does not take. The value is stored on the job and a scheduled re-tile keeps it. The tiles land at `/api/v1/assets/{id}/tileset.json`, with content under `/api/v1/assets/{id}/tiles/{file}` from the native tiler and `/api/v1/assets/{id}/data/{file}` from mago.

A mesh upload takes a `mesh_compression` field: `meshopt` (the default), `draco`, `quantization` or `none`. `quantization` stores positions as 16-bit and normals as 8-bit integers under `KHR_mesh_quantization`, which needs no decoder. Any other value answers 400. The job stores the value, and a scheduled re-tile reuses it. `POST /api/v1/assets/{id}/tile` writes uncompressed tiles. Files that go to mago ignore the field. A point cloud takes `meshopt` or `none`, and the other two answer 400: glTF has no Draco points, and styles by `POSITION` need metres.

`meshopt` writes `EXT_meshopt_compression` and keeps the vertex values of a mesh exact. Point positions are rounded to steps of a quarter of a millimetre, or larger steps in a tile over 4 km wide. `draco` writes `KHR_draco_mesh_compression` and quantizes each tile to 14 position bits, 10 normal bits and 12 UV bits. Both list their extension in `extensionsRequired` and carry no uncompressed copy, so a viewer without the decoder cannot load the tile.

To check tiles against the decoders CesiumJS ships, write the fixtures with `TILETOPIA_TILE_FIXTURE_DIR=<dir> cargo test -p tiletopia-core --test compressed_glb`, then run `node scripts/check_compressed_tiles_with_cesium.mjs <cesium package dir> <dir>`.

### Gaussian splats

Three kinds of file are Gaussian splat captures, on both upload routes and in `tiletopia tile`:

- A training `.ply`, whose vertex element has any of `f_dc_0` to `f_dc_2`, `opacity`, `scale_0` to `scale_2`, `rot_0` to `rot_3` or an `f_rest_` property. It must be `binary_little_endian`, with `x`, `y`, `z` and all of those as `float`, and 0, 9, 24 or 45 `f_rest_` properties for spherical harmonics degree 0 to 3. Other vertex properties, such as `nx`, are skipped
- A compressed `.ply` as SuperSplat writes it, whose vertex element has `packed_position`. Its `chunk` element has the bounds of each 256 splats and its `sh` element, if any, the higher spherical harmonics
- An `.spz` of version 2, 3 or 4. Degree 4 spherical harmonics are dropped, since `KHR_gaussian_splatting` ends at degree 3. Version 1 is refused, since it [was never released](https://github.com/nianticlabs/spz/blob/main/src/cc/load-spz.cc)

Any other PLY tiles as a point cloud. The job fails naming a missing property, a NaN or infinite value, or a rotation of zero length. An `opacity` of positive infinity is an opaque splat, as the spz library writes one.

A capture is placed at the upload's `longitude`, `latitude` and `height`. `crs` is ignored. The `x`, `y` and `z` of a PLY are metres east, north and up. SPZ has axes of its own: `x` points right, `y` up and `z` back, so they are placed as east, up and south. An SPZ that names another coordinate system in its `SPZ_ADOBE_coordinate_system` record is turned to match, and one with left handed axes is refused. An SPZ sent without them is placed, turned and scaled by its [`SPZ_NIANTIC_georeference`](https://github.com/nianticlabs/spz/blob/main/extensions/README.md) record, when the record is in a geocentric CRS with an EPSG code. A record that defines a CRS of its own, breaks the rules of that page or is missing fails the job naming the reason. The spz library reads training PLY files as right, down, forward, so a capture trained in camera coordinates needs rotating to z up before upload, or saving as SPZ with that library.

Each tile is a GLB with one POINTS primitive whose data is one SPZ blob, listing `KHR_gaussian_splatting` and `KHR_gaussian_splatting_compression_spz_2` in `extensionsRequired`. The tileset names both under `3DTILES_content_gltf`, which is what CesiumJS checks before it draws tiles as splats. The SPZ is version 3, which spz 2.0.0 writes and Cesium ion's own splat tiles carry. It stores log scales, opacity before the sigmoid and the DC coefficients, and the decoder turns them into the linear scale, the 0 to 1 opacity in `COLOR_0` alpha and the colour `0.5 + 0.282095 * dc`. The ratified `KHR_gaussian_splatting` asks for an `OPACITY` attribute, and these tiles carry opacity in `COLOR_0` alpha as the SPZ extension maps it, which is what CesiumJS reads.

SPZ is lossy. Positions keep 12 fractional bits, about a quarter millimetre, and fewer in a tile more than 4 km across. Log scales keep steps of 1/16 between -10 and 5.94, rotations 9 bits a component, opacity and colour 8 bits, and higher spherical harmonics 8 bits between -1 and 1. Values outside those ranges are clamped, as the spz encoder clamps them. An SPZ of version 3 or 4 with up to 12 fractional bits and degree 3 keeps every stored value in the leaf tiles.

The tile tree is an octree over the splat centres. A cell with up to 32,768 splats is a leaf and holds them unmerged. A larger cell is split in eight and gets a coarser tile of its own with at most 32,768 splats, merged from its children's tiles:

- The cell starts as one group. The group with the largest merge error, its opacity times the squared distance merging moves it, is split at the weighted mean of its widest axis until there are 32,768. A group's error grows with the variance of its colours, so detail with contrast is merged last. A splat alone in its group is unchanged
- A group becomes one splat as in [Kerbl et al. 2024](https://arxiv.org/abs/2406.12080), section 4.1. Each splat weighs its opacity times its projected area. Position, colour and spherical harmonics are weighted means, the covariance is the weighted covariance of the splats plus that of their centres, and the opacity is the summed weight over the merged splat's area. The paper keeps opacities over 1, and SPZ cannot store them, so they stop at 1

Each tile's bounding box holds every splat of its subtree and its own out to 3 times their largest scale, the 3 sigma cut-off of the `KHR_gaussian_splatting` ellipse kernel. CesiumJS draws a splat out to 2 times its largest scale. Refinement is `REPLACE`, leaves have geometric error 0 and a coarser tile has an eighth of the half diagonal of its octree cell. More than 32,768 splats in one cell 20 levels down fails the job.

The job sorts the capture on disk, so its memory does not grow with the capture. It uses up to 160 bytes of temporary disk a splat in the asset's directory, and deletes them at the end. A server job takes 100 million splats at most, which a training PLY under the 4 GiB upload limit cannot reach and an SPZ can. `tiletopia tile` has no limit. 12,165,224 splats at degree 3 tiled in about a minute with a peak of 46 MB resident.

Measured on 2026-12-23 in CesiumJS 1.148 on a [drone capture of a campus](https://huggingface.co/datasets/mofashaoye/3dgs) with 6,082,612 splats at degree 3, against full detail drawn at four times the width and height and averaged down. PSNR in dB, where each level is drawn alone:

| Camera distance | Full detail | Root tile | Level 1 | Level 2 | Default refinement | Splats drawn by default |
|---|---|---|---|---|---|---|
| 12 | 28.99 | 23.59 | 26.98 | 30.38 | 30.19 | 1,597,580 |
| 25 | 27.78 | 27.56 | 30.87 | 29.59 | 29.59 | 561,698 |
| 50 | 24.98 | 28.86 | 25.75 | 24.19 | 25.75 | 131,149 |

The capture is about 9 units across. CesiumJS leaves out splats under about 2 pixels, so from far away a merged level is nearer the averaged image than full detail is.

The tiles need WebGL 2 and `ThirdParty/wasm_splats_bg.wasm` from the Cesium build. A client without the SPZ extension cannot load them, since the tiles carry no uncompressed copy. The SPZ extension draft asks for left, up, front packing. These tiles hold the capture's own axes with a node matrix and root transform that place them, as Cesium ion's splat tiles do, and CesiumJS unpacks SPZ with no axis conversion. A decoder that converts from left, up, front negates the stored x and z.

### Voxels

A netCDF upload (`.nc`, `.nc4`, classic or netCDF-4) becomes a 3D Tiles 1.1 voxel tileset with implicit octree tiling. Each tile is a GLB with `EXT_primitive_voxels`, and its values are `FLOAT32` properties through `EXT_structural_metadata`. The asset's `asset_type` is `voxels`.

A variable is tiled when it has longitude and latitude, or `x` and `y` in metres, as one-dimensional coordinate variables, and a vertical axis of two or more levels. It may also have a time axis. The axes can be in any order. The vertical axis is one of:

- a height or depth in metres, kilometres, centimetres or feet. It runs down when `positive` is `down`, or when it has no `positive` and is named depth
- a pressure, when the file has a geopotential or geopotential height on the same levels. Each column of cells then gets heights of its own, and the geopotential is left out of the tileset

A file without either answers 400 with the reason, and so do sigma and model levels, curvilinear grids, and variables that are only in netCDF-4 groups. Chunks over 128 MiB, and filters other than deflate, shuffle and Fletcher-32, are refused.

| Field of `POST /api/v1/assets` | Meaning |
|---|---|
| `voxel_variables` | Comma separated variable names, up to 8, all on one grid. Without it every variable on the largest grid is tiled, and a grid with more than 8 answers 400 naming them |
| `time_step` | The time step to tile, counted from 0, which is the default. `metadata.properties.time` in the tileset has its time as the file writes it |
| `longitude`, `latitude` | The place of the center of a grid in metres that names no CRS, with `x` east and `y` north |
| `crs` | An EPSG code, WKT or a PROJ string for a grid in metres that names no CRS. A `grid_mapping` in the file is used before it |

A tileset has one time step, because CesiumJS 1.148.1 rejects every other keyframe of a 3D Tiles voxel provider. Upload the file once per step to show several.

A grid in longitude and latitude makes a `region`. A grid in metres makes a `box` while the corners of a flat box are within one voxel's height of the curved earth, and otherwise a `region` on longitudes and latitudes with cells of the same size. Heights are used as heights above the WGS 84 ellipsoid, without a geoid correction.

Each voxel has the value of the source cell its center is in, never a mix of two. An octree has the same power of two of tiles on every axis, so the voxel count along an axis can be a few percent over the source's. A grid around the whole earth starts at 180 degrees west, half a cell off a source with a cell centered there. Uneven levels are resampled to even heights: as many slices as the thinnest level needs, 4 times that on pressure levels, and 512 at most. A level thinner than a slice can then be missed, such as the 5 m levels at the top of a 5,500 m ocean. Coarser tiles average the values of their 8 children and skip missing ones.

A missing value is `9.969209968386869e36`, `NC_FILL_FLOAT`, and is `noData` in the schema and the tiles. CesiumJS 1.148.1 draws it like any other value, so give the primitive a shader that hides it. `NAME` is a key of `schema.classes.voxel.properties`, the variable's name with other characters than letters and digits turned into `_`:

```js
const provider = await Cesium.Cesium3DTilesVoxelProvider.fromUrl(await Cesium.IonResource.fromAssetId(id))
const voxels = viewer.scene.primitives.add(new Cesium.VoxelPrimitive({
  provider,
  customShader: new Cesium.CustomShader({
    fragmentShaderText: `void fragmentMain(FragmentInput fsInput, inout czm_modelMaterial material) {
      float low = fsInput.metadataStatistics.NAME.min;
      float high = fsInput.metadataStatistics.NAME.max;
      float value = fsInput.metadata.NAME;
      material.diffuse = vec3((value - low) / (high - low));
      material.alpha = value > high ? 0.0 : 1.0;
    }`,
  }),
}))
voxels.nearestSampling = true
```

`Cesium3DTileset` does not load voxels, and the extensions are drafts. `nearestSampling` keeps the shader from mixing values with missing ones. Tiles carry no `padding`, because CesiumJS 1.147 and 1.148.1 report the wrong `orientedBoundingBox` for a picked cell of a padded tile, and linear sampling shows the seams between tiles. Tiles with no value are not written, and CesiumJS raises `tileFailed` for each one it asks for.

One upload is at most 1,073,741,824 values, counted as voxels of the finest level times variables, and 33,554,432 voxels on one level. The job works in scratch files in the asset's directory, up to 4.6 GiB that are deleted at the end, and reads the source in blocks of 4,194,304 cells.

In Ion's upload flow the `sourceType` is `NETCDF` with type `3DTILES`. Ion's REST description does not name one for its voxel tiler, so the name is this server's. `position` and `inputCrs` do what `longitude`, `latitude` and `crs` do above. The first time step is tiled.

### Reality capture meshes

An OBJ, glTF or GLB from photogrammetry goes to an out-of-core tiler, `crates/tiletopia-capture`, when:

- its Ion `sourceType` is `3D_CAPTURE`
- it is the model of a [photo set](#photo-sets)
- it is any other OBJ, glTF or GLB that takes more than 341 MiB to read into memory, by the estimate of `tiletopia_capture::bytes_read_into_memory`
- `tiletopia tile` reads it

One asset may have any number of model files, each with any number of textures. Vertices, faces and textures are written to scratch files in the asset's directory, the triangles are split in space until a part fits one tile, and coarser tiles are built from finished finer ones. The memory used does not follow the model's size. The first 25 blocks by name of Melbourne's 2018 photomesh, `Tile_+003_+005` to `Tile_+005_+014`, 4.2 million triangles and 25 textures of 8192x8192, 640 MB in all, tiled with JPEG textures in 5 to 6 minutes on 2 cores to 908 tiles, with a peak of 311 to 323 MB of private memory over three runs limited to 512 MiB, and about 620 MB of scratch files. KTX2 takes most of a tiling's time: the whole photomesh, 70.3 million triangles, tiled in 17 minutes 54 seconds with KTX2 and in 4 minutes 45 seconds without on 48 threads.

A tile has at most 50,000 triangles and one texture atlas. The finest tiles copy their texels from the source textures at the source's resolution, in an atlas of up to 4096 pixels a side. Each coarser tile replaces 2 to 4 finer ones. It keeps the share of one of them in triangles, simplified by meshopt, and gets new texture charts whose texels are read from the finer tiles, in an atlas of up to 2048 pixels a side. With KTX2 every atlas has at most 2048 pixels a side. For a [photo set](#photo-sets) it has at most 1024, and a tile at most 25,000 triangles, so there are about four times as many tiles. Every vertex and edge a tile shares with triangles outside it is kept, so tiles of any two levels meet without a crack. An edge that is open in the source, such as where two blocks of an export end, is moved by at most about 1/1024 of a coarser tile's size. Vertices are rounded to one grid for the whole model, at most 1/1024 m apart unless the model is over 16 km across. `meshopt` and `draco` tiles store grid positions exactly, as 16-bit integers for a tile up to 65,535 steps wide and as floats for a wider one.

A coarser tile's geometric error is the larger of two measured values. One is the distance within which 99.9% of the 8,192 to 32,768 points sampled on the source surface have the tile's surface. The other is 16 times the tile's texel size when that is coarser than the source's, so at CesiumJS's default `maximumScreenSpaceError` of 16 a tile is replaced when its texels get wider than a pixel. The last 0.1% is left out because one lamp post in a city block would make the block load at four times the distance. A thin mast can so be missing from the coarser tiles, and a loose piece up to 1/128 of the tile's size is removed from them. The finest tiles have error 0.

Tiles are drawn unlit through `KHR_materials_unlit`, because the photos already hold the light, and have no normals. A model with no readable texture gets normals instead. Source normals, vertex colours and transparency are not read, and an OBJ's `Kd` is ignored on a material that has a `map_Kd`. A texture that repeats is copied as often as it repeats, so a CAD model with brick textures is better sent as `3D_MODEL`.

An OBJ capture is z up, as Ion takes it, and a glTF is y up. A capture is placed by the first of these it has:

- `position`, for a model in metres around that point
- `inputCrs`, an EPSG code, WKT or a PROJ string
- a `metadata.xml` beside the first model or in a folder above it, as ContextCapture and DJI Terra write. `SRS` is `EPSG:<code>`, `EPSG:<horizontal>+<vertical>` or `ENU:<latitude>,<longitude>`

`SRSOrigin` is added to the vertices with the last two. Heights of a vertical CRS are taken as ellipsoidal without its [geoid grid](#geoid-grids), and the job names the grid in `error`.

The original of a `3D_CAPTURE` is not read back into memory, so its sections, DXF exports, clips and clipping polygons are refused, saying so. The same routes refuse any other OBJ, glTF or GLB past 341 MiB, naming its size.

These fail the job naming the reason: over 120,000,000 triangles, a texture over 32,768 pixels a side, a progressive JPEG over 8192x8192 pixels, a face that names a missing vertex, glTF JSON over 64 MiB, and a glTF with a required extension the reader has not. Baseline JPEG and non-interlaced PNG textures are read in bands of rows. Any other image is decoded whole in at most 256 MiB, and one past that leaves its faces untextured.

### Photo sets

`POST /api/v1/assets` with a `.zip` of geotagged JPEG photos runs [OpenDroneMap](https://github.com/OpenDroneMap/ODM) on them through a [NodeODM](https://github.com/OpenDroneMap/NodeODM) server and tiles the textured mesh it writes. This server does no reconstruction of its own, so `TILETOPIA_NODEODM_URL` has to name a node:

```bash
docker run -p 3001:3000 opendronemap/nodeodm
TILETOPIA_NODEODM_URL=http://localhost:3001 TILETOPIA_ION_BASE_URL=http://localhost:3000 TILETOPIA_JWT_SECRET=$(openssl rand -hex 32) tiletopia serve --data-dir ./data --port 3000
```

Without the variable a zip upload answers 400 naming it, and a re-tile of a stored photo set fails its job naming it. No token is sent to the node, so a node started with `--token` refuses every call.

Every file in the zip must be a `.jpg` or `.jpeg` with EXIF `GPSLatitude` and `GPSLongitude`, at most 128 MiB, and with a file name no other photo in the zip has, folders aside. Photos that unpack to more than twice the zip's size are refused. Each of these answers 400 naming the entry.

The upload takes `photogrammetry_preset`, `default` when absent, and `mesh_compression` as a mesh upload does. `fast`, `default` and `high_quality` set ODM's `feature-quality`, `pc-quality`, `mesh-size` and `mesh-octree-depth`, and `GET /api/v1/photogrammetry/presets` lists them with their ODM options. `default` is ODM's own defaults. Any other value answers 400, and so does the field on a file that is not a zip. `longitude`, `latitude`, `crs` and `texture_compression=ktx2` on a zip answer 400.

The upload answers 201 with the asset's `id` and a `job_id`. `GET /api/v1/jobs/{id}` reports `progress`, 0 to 0.1 while the photos go to the node and 0.1 to 0.9 while ODM runs. A task that fails puts ODM's error and the last 20 lines of its console in the job's `error`. Deleting the asset, or passing `TILETOPIA_PHOTOGRAMMETRY_TIMEOUT_SECS`, cancels and removes the task on the node, and stops a running download of its result. A tiler already running when the asset is deleted runs to its end, then the job removes what it wrote and fails naming the delete. Other jobs keep running while the node works, and NodeODM queues tasks past its own `parallel_queue_processing` limit, so this server has no limit of its own on reconstructions. Sending the photos takes one of the two build slots that imagery and DEM builds use. Tiling the result takes its turn with every other tiling job, one at a time, so `progress` can stay at 0.9 while the job waits. A re-tile of an asset stays `queued` until the asset's running reconstruction ends. A job running when the server stops fails at the next `serve` naming the restart, and `POST /api/v1/assets/{id}/tile` runs it again. Its task stays on the node until NodeODM's `cleanup_tasks_after` removes it once finished.

The tiles land at `/api/v1/assets/{id}/tileset.json`. The model is placed by the UTM zone and offset in ODM's `odm_georeferencing/coords.txt`, with ODM's heights unchanged. It is tiled as a [reality capture mesh](#reality-capture-meshes), and a model with no readable texture fails its job.

### Tile server

- REST API for assets, tiling jobs and access control, with multipart upload and CORS
- WebSocket at `/api/v1/realtime/{room}` for presence, cursors, chat and view sync. It relays six message types and logs and drops anything else
- JWT authentication. `TILETOPIA_JWT_SECRET` (32 bytes or more, not only whitespace) is required to serve, and `TILETOPIA_AUTH_DISABLED=true` turns the auth middleware off. Routes with no role or owner check of their own are then open to anonymous callers, and routes that check a role or an owner still need a token
- `POST /api/v1/auth/signup` and `POST /api/v1/auth/login` answer a token good for 24 hours. A signup gets the `viewer` role. `tiletopia set-role <email> admin` promotes a user directly in the SQLite database, so the first admin needs no admin route. Sign-out, password links, single sign-on and organizations are in [Accounts](#accounts)
- Roles `admin`, `editor` and `viewer`, plus per-asset ownership on writes
- 3D annotation layers, persisted, with owner-or-admin writes
- Admin routes under `/api/v1/admin/` for stats, health, jobs and user management

### Tiling jobs

- A queued job starts as soon as its memory is free. Set `TILETOPIA_MEMORY_LIMIT_MIB` to the container's memory limit. Two thirds of 1 GiB are kept for requests that build something in memory, and jobs share the rest, which is 1365 MiB by default. One job gets at most all but 341 MiB of that, so another user's job can start beside it
- Each job takes its share before it starts, from the point or sample counts in the file headers. An OBJ, glTF or GLB takes 341 MiB, or 548 MiB with KTX2 in the [out-of-core tiler](#reality-capture-meshes). A job in that tiler also takes the memory that is free, up to 96 MiB for each core past the second, or 400 MiB for each past the first with KTX2, and leaves 341 MiB for another job. Any other mesh or IFC takes ten times its files' size and a vector file twenty times, and neither takes less than 341 MiB. A [raster op](#raster-ops) takes what its columns and bands need. A job that needs more than one job gets takes the most one job gets, and fails naming its own limit if the file is past it
- The user with the fewest running jobs goes next, then the one who has waited longest. One user's second job starts only while 341 MiB stay free for someone else
- At most 3 raster ops run at once, since they share the processors. A running one is stopped when a user with no running job queues a job that has no room, and stopping ops makes the room. As few ops as possible are stopped. The op is `queued` again, its owner goes to the back of the line, and it starts over later. An op is stopped once at most, and does not stop others after that. `find_buildings` is stopped each time, after the part in work, and goes on with the next one. It is not stopped for a job that was waiting already when the op started. A photo set that waits for memory after NodeODM also stops ops, those of its own user too. Uploads that are being tiled are not stopped
- `progress` runs from 0 to 1 by points read, triangles, splats, terrain tiles or files done, and is written twice a second. A vector job that goes to mago takes it from the files and tiles mago logs. A photo set reaches 0.9 while NodeODM works
- `POST /api/v1/jobs/{id}/cancel` cancels a job. It takes the asset's owner or an admin. A queued job answers 200 and is `cancelled`. A running one answers 202 and is `cancelled` once its tiler has stopped and its files are gone. A job that has ended answers 409. Deleting the asset cancels its jobs
- A tiler stops at its next progress report. Reading one DEM, raster or mesh file is not interrupted
- A 3D Tiles or terrain job writes to `<data-dir>/{asset_id}/tiling-in-progress`. When it is done, that directory becomes `<data-dir>/tilings/{asset_id}/{job_id}/`, and the asset's `tiling_id` is set to the job. Tiles of the job before are served until then, and a cancelled or failed re-tile leaves them. The replaced directory is removed after the job. A directory that could not be removed is tried again after the next job, asset delete or start of the server
- A job that reads an uploaded terrain as its base terrain reads the tiles it started with to its end, and they are removed after it when the base was tiled again meanwhile. A clip or clipping polygon of a model on such a base fails instead, and `error` says to send the request again
- An asset whose first job is cancelled reads `ERROR` on the Ion routes
- A job that was running when the server stopped is queued again at startup and takes the most memory one job gets. After its third stop, or with its input gone, it fails. A photo set starts over on NodeODM, and its task from before the stop stays on the node

Several main files in one Ion upload:

- Point clouds of one CRS keep it. Clouds of different CRSs are each taken to geocentric coordinates and merged there. Their points together count against the job's limit. A Gaussian splat PLY must be the only file
- DEM files become one terrain, each read in its own CRS and to its own depth. Where two cover the same ground the finer one is used. The gap of one sample between files that abut is interpolated across, and a void in one file is taken from another that has the ground. One file is in memory at a time
- Rasters become one layer of up to 256 files, all with the same bands and sample type. Files of one CRS are read as one image, so there is no gap where they meet. Where two overlap the finer one is on top, then the one whose name sorts first
- Vector files of any formats become the layers of one tileset. When one of them goes to mago, all of them must be GeoJSON and TopoJSON, or all GeoPackage, or all KML and KMZ

### Terrain and analysis

- Quantized-mesh terrain from DEM files, quadtree tiled, and from DEM uploads, which need no extra step (see [Terrain sources](#terrain-sources))
- Prebuilt terrain bundles: serve a `ctb-tile` directory as a Cesium terrain source with no Ion token
- `/api/v1/terrain/` reads the DEM file of each one-degree cell under `<data-dir>/dem`, and the SRTM tile of a cell that has none. A request over more than four cells reads only the DEM files. A failed download or a DEM file that cannot be read answers 503 rather than a flat mesh
- `/api/v1/terrain/global/` serves the whole Earth from Copernicus DEM GLO-30, generated on request and cached on disk (see [Global terrain](#global-terrain))
- `/api/v1/elevation/point?lat=&lon=` and `/api/v1/elevation/profile?path=lon,lat;lon,lat` read the same DEM and report which store answered. Ground no DEM covers is a 404. A profile takes 2 to 512 points in at most 16 cells of one degree, and more cells answer 400
- `POST /api/v1/raster-ops` runs one of 61 ops over a raster you uploaded or over the terrain the elevation routes read: relief, streams, basins and floods, visible ground, sunlight, contours, walking time and cheapest paths, filters, band math and classes. It gives a map layer and a GeoTIFF, or GeoJSON (see [Raster ops](#raster-ops))
- `POST /api/v1/image-periods` computes vegetation, water, burned land, moisture, built-up land or ground temperature from the clear satellite images of a period, the difference of two periods, the trend over years, a date with its clouds filled, or the growing season (see [Satellite images of a period](#satellite-images-of-a-period))
- `POST /api/v1/geodatabases/geopackage` takes a zip with one Esri file geodatabase as `file` and each wanted layer as `layer`, and answers a GeoPackage with those layers. A layer the geodatabase does not have is left out, and 400 is the answer when it has none of them. The geodatabase is at most 512 MiB, packed and unpacked, and nothing is stored. It needs the editor role, and each user converts one at a time
- `POST /api/v1/scenes` takes a raw Pleiades, SPOT or WorldView delivery, a GeoTIFF with RPC numbers or a Sentinel-1 GRD product, and `POST /api/v1/scenes/{id}/orthorectify` sets one of its images onto the terrain as a map layer and a GeoTIFF (see [Raw satellite scenes](#raw-satellite-scenes))

### Storage limit

Files are stored on the local filesystem. Each account stores 10 GiB at most, and `TILETOPIA_STORAGE_LIMIT_GIB` sets another whole number of GiB for every account, admins included. Any other value refuses startup.

- Uploaded files, their tiles, results of raster ops, surfaces, scans and image periods, raw scenes, archives, exports, vector tilesets, change reports, BCF files and story images count. A file belongs to the owner of its asset, so a version that an admin uploads for someone counts for that person. Elevation, terrain and building caches and the database count for nobody
- An upload that does not fit answers 507 before its bytes are kept, from its `Content-Length` or as it arrives. The S3 endpoint of Ion uploads answers 403 `QuotaExceeded`, because S3 clients retry a 5xx. The answer has the used and the allowed amount
- An op, a tiling, an import, an archive or an export of an account at its limit answers 507. A job whose files outgrow the limit is stopped, its result is deleted, and its `error` has the same text. A re-tile needs room for the new tiles beside the old ones
- `GET /api/v1/storage` answers `used_bytes` and `limit_bytes`. Uploads and jobs that are running count with what they have claimed so far
- Sizes are measured on disk when an upload, an edit or a job ends, and again for all files at startup. Deleting the asset, archive, export, tileset, scene or story frees its space at once
- With `TILETOPIA_AUTH_DISABLED=true` nothing changes, since every route that stores a file needs a token

### Webhooks

- `POST /api/v1/webhooks` registers a target URL and the events it wants, and returns a `whsec_` signing secret once. Editor or admin, and a subscription belongs to whoever created it
- Four events: `job.completed`, `job.failed` and `job.cancelled` when a tiling job settles, `asset.deleted` when an asset is removed
- Every delivery carries `X-TileTopia-Signature: sha256=<hex>`, the HMAC-SHA256 of the request body under that secret
- A failed delivery is retried three times, 30, 60 and 120 seconds apart, then dropped. `GET /api/v1/webhooks/deliveries` reports what happened
- Loopback, private and link-local addresses are refused at subscription and at delivery. `TILETOPIA_WEBHOOK_ALLOW_PRIVATE_HOSTS=true` allows them, for a receiver on a local network. With it set, anyone who can create a subscription can make the server post to those addresses, cloud metadata addresses included
- Pending deliveries are held in memory, so a restart drops what has not gone out

### Exports

- `POST /api/v1/exports` takes an `asset_id` and a `format`, answers 202 with a queued job, and encodes in the background. One export runs at a time, and the rest read `Queued`. Editor or admin. `GET /api/v1/exports/{id}` polls it, and `GET /api/v1/exports/download/{id}` returns the file while the job reads `Ready`. `DELETE /api/v1/exports/{id}` removes an export that has ended, and a restart removes all of them. Another caller's job id answers 404
- `GET /api/v1/exports/formats` lists the formats: `3dtiles_zip`, `las`, `laz`, `terrain_bundle`, `obj`, `offline_viewer`. Any other `format` answers 400 with this list. A field other than `asset_id` and `format` answers 422
- `3dtiles_zip` is the asset's `tileset.json` and the tiles it references. An asset with no tileset, such as terrain or imagery, fails the job. So does an asset that is tiled again during the export, for `offline_viewer` too
- `terrain_bundle` is the quantized-mesh bundle tiled from the asset's DEM, in EPSG:4326. An asset with no DEM, or whose DEM could not be tiled, fails the job, and so does one that is tiled again during the export
- `las`, `laz` and `obj` are written from an uploaded point cloud, in EPSG:4326 longitude and latitude with heights in metres. The source CRS is the one the tiling job used, the file's or the upload's `crs`. A point cloud with neither keeps its own coordinates, and its `las` or `laz` has no CRS record. `las` and `laz` are LAS 1.2 with RGB when the upload has any. Any other asset, or a point cloud with no points, fails the job
- `las`, `laz` and `obj` take at most 11,184,810 points, 32 bytes each in a third of the 1 GiB task. A larger cloud answers 422 with its count, and no job is created
- `offline_viewer` zips the asset's tileset with a CesiumJS page and a `serve.py` that serves the directory over HTTP. The original upload is left out
- The bundle includes CesiumJS when `TILETOPIA_CESIUM_DIR` names a `Build/Cesium` directory to copy in. The Docker image ships CesiumJS 1.148.1 at `/opt/tiletopia/cesium` and sets the variable, so a bundle from the image opens with no network. With the variable unset, the page loads CesiumJS from cesium.com and says on screen that it needs the network
- A finished export is downloadable for 7 days. After that the job reads `Expired` and the download answers 410 with the expiry time
- Export job records are held in memory. The `prune_export_files` scheduled action removes the directories of expired jobs and, separately, directories whose newest file is older than a configured age, which covers files whose job record a restart dropped

### Scheduled jobs

- `POST /api/v1/scheduler/jobs` stores a job: a name, an action, a schedule, and whether it is enabled. Editor or admin, and a job belongs to whoever created it
- Three actions: `retile_asset` puts an asset back on the tiling queue with the placement its last job carried, `prune_export_files` removes expired and aged export directories, `prune_finished_jobs` removes settled rows from the `jobs` table past an age and keeps each asset's newest. Only an admin can schedule the two prune actions
- Three schedules: `interval` in seconds, `cron` as five standard fields (minute hour day-of-month month day-of-week, at second 0, UTC, with Sunday as 0 or 7 or weekday names), and `one_shot` at a future time
- A worker wakes every second, runs what is due, and writes `last_run`, `last_outcome` and `run_count` (finished runs only) to the row. A one-shot disables itself after it runs
- A failed run keeps its error on the row and is retried on the next tick. Three failures in a row disable the job

### Audit trail

- Every mutation that passed a role gate and answered 2xx writes one row to SQLite: asset create, delete and re-tile, a raster op, a scan op, making an asset public or private, replacing its tile key, annotation writes, export start, tileset create and delete, webhook and scheduled job writes, org create, admin user delete, role change and org change, token create, change and delete, label writes, story create, update and delete, `PUT /api/v1/users/me`, and the Ion-compat asset create, change, delete and label changes
- A row for a request made with an access token has the account behind the token as its user, and the token's id in `details`
- A row records the JWT `sub`, the action (`Create`, `Delete`, `PermissionChange` and so on), the resource type and id, the method, path and status, and the peer address. Refusals are not recorded, so a caller cannot fill the table by being refused in a loop
- The address is the direct socket peer, which is the proxy when one fronts the server. `X-Forwarded-For` is not read
- `GET /api/v1/audit` reads the rows back newest first, instance-admin only, filtered by `user_id`, `action`, `resource_type`, `from`, `to` and `limit` (100 by default, 1000 at most)
- `TILETOPIA_AUDIT_RETENTION_DAYS` sets how long a row is kept, 30 by default. A sweep runs hourly. `0`, a negative number, or anything that is not a whole number of days turns the sweep off

### Cesium Ion compatibility

- `GET /v1/assets`, `/v1/assets/{id}` and `/v1/assets/{id}/endpoint` resolve asset ids and endpoints the way Ion does. `PATCH` takes `name` and `description`, and `DELETE` removes the asset
- [Access tokens](#access-tokens) are made through Ion's `/v2/tokens` and sent as `Authorization: Bearer`, or as `?access_token=` where CesiumJS sends `Ion.defaultAccessToken`. An app built for Ion sets two values, `Cesium.Ion.defaultServer = 'https://tiles.example.com/'` and `Cesium.Ion.defaultAccessToken = 'ttk_...'`
- `GET /v1/assets` takes Ion's `limit`, `page`, `search`, `sortBy`, `sortOrder`, `status` and `type`, and answers `Link` headers for the next and previous page. `search` also matches label names. `labelId`, which Ion does not have, keeps the assets with any of the labels named
- `/v1/labels` and `/v1/assets/{id}/labels` follow Ion. A label belongs to one account and goes only on that account's assets. An empty `labelIds` removes every label from the asset. `stories` is always 0, because stories have no labels here
- `GET /v1/me` answers `id`, a number derived from the account's id, and `scopes`, plus `username`, `email` and `storage` with `profile:read`. `storage` has `used`, `available` and `total` of the [storage limit](#storage-limit). `emailVerified`, `avatar` and `beta` are left out
- `GET /v1/coordinate-reference-system?search=` searches the names, aliases and codes of the EPSG systems projicio knows, without deprecated and vertical ones, and answers 200 of them at most
- `/v1/geocode/search` and `/v1/geocode/autocomplete`, which `IonGeocoderService` calls, ask the [geokode](https://github.com/GeoLang/geokode) server `TILETOPIA_GEOCODER_URL` names, and answer 404 when it is unset. Each request to it has a 60 second token signed with `TILETOPIA_JWT_SECRET`, so the variable must name a geokode server you run. `geocoder=google` and `geocoder=bing` answer 400
- `Cesium.Viewer` asks for Ion's world imagery, asset 2, and draws no globe without it. Set [World imagery](#world-imagery), or give the viewer `baseLayer: false` and `baseLayerPicker: false`
- New assets get ids from 5 up, because CesiumJS asks for world terrain as 1 and world imagery as 2, 3 and 4. Assets a server already has keep their ids
- The asset routes also take a login as `Authorization: Bearer <jwt>`, and answer only for assets the caller may view, see [Access](#access). With an `Authorization` header on the request, `access_token` is not read
- A terrain asset resolves to the quantized-mesh tiles of its DEM upload
- An imagery asset resolves to `externalType: URL_TEMPLATE`. CesiumJS 1.147 drew one through `IonImageryProvider.fromAssetId` on 2026-12-16
- A hosted KML or GeoJSON resolves to type `KML` or `GEOJSON` with the document's own URL. CesiumJS 1.148.1 drew both through `KmlDataSource.load` and `GeoJsonDataSource.load` of `await IonResource.fromAssetId(id)` on 2026-12-23
- A CZML asset resolves to type `CZML` with the document's own URL. CesiumJS 1.147 drew one through `CzmlDataSource.load(await IonResource.fromAssetId(id))` on 2026-12-16
- `TILETOPIA_GLOBAL_TERRAIN_ION_ASSET_ID` resolves one id to the global terrain, with the Copernicus notice in `attributions`. New assets never take that id
- `TILETOPIA_OSM_BUILDINGS_ION_ASSET_ID` resolves one id to the [global buildings](#global-buildings) the same way

Ion's upload flow runs against this server:

- `POST /v1/assets` (editor) takes `name`, `description`, `type` and `options.sourceType`, and answers 200 with `assetMetadata`, `uploadLocation` and `onComplete`. `3DTILES` takes `POINT_CLOUD`, `3D_MODEL`, `3D_CAPTURE`, `BIM_CAD`, `CITYGML`, `KML`, `VECTOR_DATA`, `GEOJSON` and `NETCDF`. `IMAGERY` takes `RASTER_IMAGERY` and `TERRAIN` takes `RASTER_TERRAIN`. `KML`, `CZML` and `GEOJSON` take the source type of the same name and host the document unchanged
- The options below are applied, and any other answers 400 naming it instead of being dropped. `attribution` is stored

| `sourceType` | Options |
|---|---|
| `3D_MODEL` | `position`, `geometryCompression`, `textureFormat` |
| `3D_CAPTURE` | `position`, `inputCrs`, `geometryCompression`, `textureFormat` |
| `BIM_CAD` | `position`, `inputCrs`, `geometryCompression`, `textureFormat`, `baseAssetId`, `existingFileBehavior` |
| `CITYGML` | `clampToTerrain`, `baseTerrainId`, `disableColors`, `disableTextures`, `position`, `geometryCompression`, `textureFormat` |
| `POINT_CLOUD` | `position`, `inputCrs`, `geometryCompression`, `gaussianSplats` |
| `KML` as `3DTILES` | `baseTerrainId` |
| `RASTER_TERRAIN` | `heightReference`, `toMeters`, `baseTerrainId`, `waterMask` |
| `NETCDF` | `position`, `inputCrs` |

- `position` is longitude, latitude and metres above the WGS84 ellipsoid
- `inputCrs` is an EPSG code, WKT or a PROJ string that projicio can convert to WGS 84, and overrides the CRS in the file. On an IFC it takes the place of the CRS its map conversion names, and an IFC with no map conversion fails with it. `inputCrs` together with `position` answers 400 on `3D_CAPTURE` and `BIM_CAD`
- `geometryCompression` is `NONE`, `DRACO`, `MESHOPT` or `QUANTIZATION`, and `DRACO` when left out. A point cloud takes `NONE` or `MESHOPT`, and `MESHOPT` when left out. `DRACO` on a point cloud answers 400, since glTF has no Draco points, and `textureFormat` is `AUTO` or `KTX2`
- `baseTerrainId` is a terrain asset the caller may view, or the [global terrain](#global-terrain)'s `TILETOPIA_GLOBAL_TERRAIN_ION_ASSET_ID`. Its heights are read while the job runs, so a terrain changed later moves nothing
- `heightReference`, `toMeters`, `waterMask` and `baseTerrainId` on `RASTER_TERRAIN` are under [Terrain sources](#terrain-sources)
- `disableColors` draws every surface white and leaves the images, `disableTextures` leaves the images out and shows the colours

`clampToTerrain` moves CityGML objects onto the base terrain, or onto the ellipsoid without `baseTerrainId`:

- An object with a `GroundSurface`, such as a building with its parts, moves up or down as one piece until the lowest ground under its floor touches it, sampled every 5 metres along the floor's edges. No corner floats, and on a slope the uphill side is in the ground. Cesium says its tiler lengthens walls instead
- `CityFurniture` moves the same way, by its lowest corners
- `Track`, `Road`, `Railway`, `Square`, `TransportationComplex`, `LandUse` and `ReliefFeature` are draped: each corner is put on the ground, after edges over 10 metres are split. The length doubles until the drape has about a million triangles at most
- Other objects keep their height, and the finished job names their number in `error`

`baseTerrainId` on a KML places its models on that terrain by their `altitudeMode`: `clampToGround`, the default, on the ground, `relativeToGround` above it, and `absolute` at its altitude, taken as ellipsoidal. Without it the ellipsoid is the ground. KML models need mago-3d-tiler, whose version 1.16.2 draws only the first model of a KML, and whose jar has no native library for arm64.

- `from` imports the source from S3, see [Archives, exports, imports and clips](#archives-exports-imports-and-clips)
- A mesh other than an IFC or a CityGML with an `srsName` needs `position` or, where it is taken, `inputCrs`. Without it the tiling job fails and the asset goes to `ERROR`. A `3D_CAPTURE` can have `inputCrs` or a `metadata.xml` instead, see [Reality capture meshes](#reality-capture-meshes), and `inputCrs` together with `position` answers 400
- `POINT_CLOUD` applies `position` to a Gaussian splat capture, a PLY or an `.spz`, and to a cloud with no CRS. A capture with neither a position nor, in an `.spz`, extension records answers 400 at `uploadComplete`. `gaussianSplats` is optional, since the file shows whether it is a capture, and a value that does not match the file answers 400. Ion takes a PLY only
- `RASTER_IMAGERY` takes `.tif`, `.tiff`, `.asc`, `.flt`, `.img` and `.jp2`, which needs a GeoJP2 or GMLJP2 box. `RASTER_TERRAIN` takes every DEM format of `POST /api/v1/assets`. An `.asc` or `.flt` needs its `.prj` beside it, since Ion's options cannot name a CRS. `.j2k`, JPEG and PNG answer 400, since Ion's options cannot send a placement
- `BIM_CAD` takes `.ifc`, `.gltf`, `.glb`, `.obj`, `.dxf` and `.dwg`, and `.ifczip` unpacks like a zip to its `.ifc`. Ion's spec has no `units` option, so a DXF or DWG whose `$INSUNITS` names no unit answers 400 at `uploadComplete`. `VECTOR_DATA` takes `.geojson`, `.json`, `.topojson`, `.gpkg`, `.kml`, `.kmz`, `.shp` with its other files, and a `.gdb` directory, zipped or as keys below `<name>.gdb/`. `KML` with type `3DTILES` takes `.kml` and `.kmz`
- `uploadLocation` is an S3 location on this server, at `TILETOPIA_ION_BASE_URL`, with credentials that last 12 hours. It takes PutObject and multipart uploads signed with Signature Version 4. Signed chunks (`STREAMING-AWS4-HMAC-SHA256-PAYLOAD`) answer 501. A proxy in front of the server must keep the `Host` header, because the signature covers it
- The files and multipart parts one set of credentials holds total at most `MAX_UPLOAD_BYTES` (4 GiB), counted as each request streams, and a request past that answers S3's `EntityTooLarge` with 400 and stores nothing. A repeat of the same key or part number replaces the earlier copy and counts once. The count is taken from the stored files again after a restart, and a request's first scan of an asset deletes files cut off by the restart
- One set of credentials holds 20,000 files and parts together, the 10,000 entries of a zip plus the 10,000 parts of one S3 multipart upload, and past that a request answers 400 `TooManyFiles`. It holds 819 open multipart uploads, which is 4 GiB over S3's 5 MiB smallest part, and past that `CreateMultipartUpload` answers 400 `TooManyMultipartUploads`
- `CompleteMultipartUpload` closes its upload before it joins the parts, so a second complete or a late part answers `NoSuchUpload`, and the join carries on if the client disconnects. A retry after a disconnect answers `NoSuchUpload` with the file already stored or about to be. It answers 200 before the join, sends a space every 10 seconds while it runs, and puts an error in the body if the join fails, as S3 does. AWS SDKs read that error and retry. If the server stops during a join, the connection is cut and the next request with those credentials reopens the upload, so the same `CompleteMultipartUpload` can be sent again. While a join runs, the joined file counts against the 4 GiB cap beside its parts, so a join that does not fit answers `EntityTooLarge` and its upload stays open
- One editor has 16 assets awaiting files at most. `POST /v1/assets` past that answers 429 until an upload completes or expires
- An asset's source is one zip, or any number of files uploaded under the prefix. A key's subdirectories are kept, so `textures/wall.png` is found by an OBJ or glTF above it. A key with an empty, `.` or `..` step or a backslash answers 403. A key that is a directory of another key, such as `a` beside `a/b`, answers 400 `ObjectKeyConflict`
- The main file is the one file whose extension the source type takes. `.mtl`, `.bin`, textures and anything else are kept beside it, and `__MACOSX` is skipped. No such file answers 400. The main file's directory becomes the asset's input, so sidecars must sit in or below that directory
- Several main files of `3D_MODEL`, `3D_CAPTURE`, `BIM_CAD` or `CITYGML` are merged into one asset, as Ion does. They share the asset's `position` and keep the offsets their coordinates have. OBJ, glTF and GLB files past the memory of one tiling job are tiled as a [reality capture mesh](#reality-capture-meshes), and other formats past it fail. A model with no geometry fails the job. An IFC must be the only model of its asset, and a second one answers 400 naming the first 20 files and counting the rest
- Several main files of `POINT_CLOUD`, `RASTER_IMAGERY`, `RASTER_TERRAIN`, `VECTOR_DATA`, `KML` or `GEOJSON` are merged into one asset too, see [Tiling jobs](#tiling-jobs)
- A zip may unpack to `MAX_UPLOAD_BYTES` (4 GiB), counted as the bytes are written, and may hold 10,000 entries. Unpacking stops with 400 when the data directory's disk has under 1 GiB free. A symbolic link, an absolute path, a `..` step, a zip uploaded beside other files, or a compression method other than stored and deflate answers 400. Every one of these refusals puts the asset in `DATA_ERROR`, except the full disk, which puts it in `ERROR`
- A zip of photos is not reconstructed on this route. `3D_CAPTURE` takes a mesh already built by photogrammetry, and Ion's own reconstruction options sit under `RASTER_IMAGERY` with type `3DTILES`, which this server refuses. Send photos to `POST /api/v1/assets`
- `POST /v1/assets/{id}/uploadComplete` answers 204 and queues the tiling job. With no file uploaded it answers 400, and with a multipart upload whose parts are not joined yet it answers 409. The asset keeps waiting in both cases. It carries on if the client disconnects. An imagery asset of one file is `COMPLETE` as soon as it answers, and one of several files is merged by a job
- `status` is `AWAITING_FILES`, `NOT_STARTED`, `IN_PROGRESS`, `COMPLETE`, `DATA_ERROR` or `ERROR`. `DATA_ERROR` means the upload is invalid or unsupported here: a file that does not parse, is cut off, has no geometry, names no place on the earth or is past a size limit. `ERROR` is every other failure, such as a full disk, a cancelled job, an expired upload or a failed mago run, whose cause mago does not report. A raster refused at `uploadComplete` is always `DATA_ERROR`, even when the server could not write its converted file. `/api/v1/assets` answers `error` for both
- `percentComplete` is the running job's `progress` while `IN_PROGRESS`, see [Tiling jobs](#tiling-jobs)
- An upload with no `uploadComplete` 12 hours after its create call goes to `ERROR` and its files are deleted. At startup, any asset still `uploading` with no job and no upload credentials goes to `error`

### Archives, exports, imports and clips

| Route | Answers |
|---|---|
| `GET`/`POST /v1/archives` | The caller's archives, with Ion's `limit`, `page`, `search`, `sortBy`, `sortOrder`, `assetId` and `clipped`, or a new one |
| `GET`/`PATCH`/`DELETE /v1/archives/{id}` | One archive. `PATCH` renames a clip and answers 400 for a `FULL` archive |
| `GET /v1/archives/{id}/download` | The file, with `Range` support, once `status` is `COMPLETE` |
| `/v1/assets/{id}/archives`, `/{archiveId}`, `/{archiveId}/download` | The same for the `FULL` archives of one asset |
| `GET`/`POST /v1/assets/{id}/exports`, `GET /v1/assets/{id}/exports/{exportId}` | Copies of an asset to an S3 bucket |
| `POST /v1/assets` with `from` | A new asset whose source is read from an S3 bucket |
| `POST /v1/assets/clipping-polygon` | A new `GEOJSON` asset with the outline of a 3D Tiles asset |

Every route takes a login, or an [access token](#access-tokens) with `archives:read`, `archives:write`, `exports:read`, `exports:write` or `assets:write`. The token goes in a header, as on Ion, and `access_token` in the query is not read. The writes need the editor role. An archive belongs to the account that created it, and any other account but an admin gets a 404. Creating an archive or an export takes the asset's owner or an admin. A token with `assetIds` sees and creates only archives whose assets are all in that list, exports only those assets, and gets 403 for an import or a clipping polygon, since both create an asset.

Deleting an asset deletes its archives and export records. Deleting an account deletes its archives, rows and files, because each is a copy that its assets' next owner can make again. An account that leaves an organization loses the archives that have one of the organization's assets in them. In both cases its unfinished exports end in `ERROR`. Files already in the bucket stay.

- `type: FULL` with `format: ZIP` is the asset as it is served: the tileset, the quantized-mesh bundle, the CZML, KML or GeoJSON document with the files beside it, or imagery as TMS PNG tiles with a `tilemapresource.xml`. The upload is left out. A voxel asset is its tileset with subtrees and voxel tiles. Imagery is rendered for the copy and is refused past 1,000,000 tiles
- An archive or export of a 3D Tiles, terrain or imagery asset ends in `ERROR` when the asset is tiled again before the copy is done, and `error` says to send the request again. The same goes for a clip or a clipping polygon of a model.
- `type: CLIP_LATITUDE_LONGITUDE_RECTANGLE` with `clipRegion` in radians takes `format` `TILESET`, a zip of a 3D Tiles 1.1 tileset, or `GLTF`, one GLB. It clips one mesh or point cloud asset, or a `TERRAIN` and `IMAGERY` pair, where the id of [global terrain](#global-terrain) counts as terrain. A clip covers 200 square kilometres at most, as on Ion
- `type: CLIP_POLYGON` with `clipPolygon`, a GeoJSON `Polygon` in degrees with holes allowed, is an addition of this server
- A clip is cut from the uploaded source at full detail. Triangles are cut on the boundary, with their normals and texture coordinates, and points are kept or dropped. An IFC clip has the elements' GlobalIds and no class or storey. A clip of a DXF or DWG drawing has no layer, handle or block properties in a GLB, and has them in a tileset. A Gaussian splat asset, PLY or SPZ, takes `TILESET` only, and its splats are filtered on disk. A photo set, a voxel, KML, GeoJSON or GeoPackage asset and the global buildings answer 400 `ASSET_NOT_CLIPPABLE`. Several merged models, point clouds or DEMs of one asset are clipped as one
- A GLB clip is y-up in metres around the centre of the area on the WGS84 ellipsoid. `asset.extras` has that centre and `eastNorthUpToEcef`, the column-major matrix from the z-up local frame. Its geometry and textures are limited to a third of 1 GiB
- A terrain clip is a grid at the DEM's own spacing, up to 1024 cells a side, with the imagery as one texture of up to 4096 pixels a side
- One `FULL` archive is written at a time, and one clip or clipping polygon. An account with several waiting clips gets its next turn after the accounts that wait for their first. A clip or clipping polygon stops after 10 minutes, and a clip of a mesh at 7,000,000 corners. An account has 16 unfinished archives at most, and past that answers 429. Archives count against the [storage limit](#storage-limit). Writing stops with `ERROR` under 1 GiB of free disk. A restart puts unfinished archives and exports in `ERROR`. `error` on an archive or export says what failed
- `POST /v1/assets/{id}/exports` takes `type: S3`, `bucket`, `prefix`, `accessKey`, `secretAccessKey` and `sessionToken`. `from` takes `type: S3`, `bucket`, `credentials`, and `keys` or `prefixes`. Azure and Sketchfab answer 400. Two additions, `endpoint` and `region`, name another S3 service. Without `endpoint` the bucket is on AWS, and without `region` it is looked up there. With `endpoint` alone the region is `us-east-1`
- Credentials are held in memory until the job ends and are not stored, logged or answered. A bucket on a private, loopback or link-local address answers 400, and so does an `endpoint` that is not https. `TILETOPIA_S3_ALLOW_PRIVATE_HOSTS=true` allows both, and then an editor can make the server send requests to those addresses, cloud metadata addresses included
- Exported objects have a `Content-Type`, and gzipped terrain tiles a `Content-Encoding`. `tileset.json`, `layer.json` and `tilemapresource.xml` are written after the files they name. A browser reads the bucket only if its CORS rules allow the page
- An import reads up to 4 GiB in 10,000 objects, 1,000 pages of keys per prefix and 6 hours. An export takes 12 hours at most. Keys are stored relative to the directory they share, so sidecars keep their place, and the rest is as after `uploadComplete`. A failed import puts the asset in `ERROR`, and `GET /api/v1/assets/{id}/jobs` has the reason
- `POST /v1/assets/clipping-polygon` takes `assetId` and `options` as Ion does: `resolution`, `gridSize` up to 8192 and `simplificationTolerance`. The outline is a grid's, so it can be a cell wider than the model, holes are filled, and parts under a thousandth of the largest are left out. Separate parts make a `MultiPolygon`. An outline of over 1,000,000 cell edges gets a coarser grid, or is refused when `resolution` was sent. Splats, terrain and imagery answer 400

### IFC elements

A tiling job on an `.ifc` or `.ifczip` writes every `IfcProject` and `IfcProduct` subtype, geometry or not, to `<asset_dir>/elements.sqlite`. The file is rebuilt on a re-tile and deleted with the asset. A store that cannot be built fails the job, which includes a file that passes a budget: property rows and object and property set pairs (each the larger of 4,000,000 and one per input byte), text bytes (the larger of 1 GiB and 16 per input byte), property visits (64 per allowed row), or 10 minutes. A stored text is cut at 64 KiB, and a list past 10000 entries is cut or left out, each with a warning on `property-index`. Materials, layers, profiles and constituents that do not decode, quantity set members that are not quantities, and quantities that are not finite are left out and counted there too.

These routes follow Ion's Asset Elements API. `{id}` is the Ion id or the asset's UUID, and an element id is its IFC `GlobalId`:

| Route | Answers |
|---|---|
| `GET /v1/assets/{id}/elements` | Elements matching `filter`, in pages of `top`, followed by `continuationToken` |
| `GET /v1/assets/{id}/elements/{elementId}` | One element and its properties |
| `PUT /v1/assets/{id}/elements/{elementId}/properties` | Replaces one existing property or quantity value |
| `GET /v1/assets/{id}/elements/search?search=` | Best matches over the GlobalId, name, class and property values, 50 a page, with `total` counting every match |
| `GET /v1/assets/{id}/elements/aggregate` | Count, min, max, avg, sum and units of `aggregations` over `filter`, per `groupBy` value when it is sent |
| `GET /v1/assets/{id}/elements/properties` | Every property key and its type |
| `GET /v1/assets/{id}/elements/properties/{key}` | The distinct values of one property, with `total` |
| `GET /v1/assets/{id}/elements/properties/values?propertyKey=&type=` | The same values of one `type`, `string`, `number` or `boolean`, as `{value, displayValue, units}` |
| `POST /v1/assets/{id}/elements/{elementId}/snap` | The point of the element's geometry a cursor snaps to, see [Snapping](#snapping) |
| `GET /v1/assets/{id}/ecef` | `ecefTransform`, the four rows of the matrix from the model's metres to ECEF |
| `GET /v1/assets/{id}/elements/source` | `convertedFrom`, `revit`, `navisworks` or `dgn` when the model was converted from such a file, otherwise null. `viewpoints`, the saved views of a Navisworks file, each with `name`, `kind` (`orthogonal` or `perspective`), `cameraViewPoint`, `cameraDirection` and `cameraUpVector` in the metres and axes of the IFC |
| `GET /v1/assets/{id}/elements/property-index` | `Completed`, and what the extraction dropped or repaired |
| `GET /v1/assets/{id}/groupings` | `baseAssetId`, the id shared by all versions of the model, and `items`, the saved groupings, each with an `id`, a `name` and `groups` of `{name, filter}` |
| `PUT`/`DELETE /v1/assets/{id}/groupings/{groupingId}` | Saves `{name, groups}` under a UUID the caller picks, or removes it |
| `GET /v1/assets/{id}/groupings/{groupingId}/quantities` | `elements`, `elementsWithoutVolume`, `cubicMetres`, `cubicMetresWithFactor` and `kgCo2e` of each group and of `notGrouped` |
| `GET /v1/assets/{id}/groupings/{groupingId}/quantities.csv` | One row per element and material: `element_id`, `name`, `class`, `storey`, `group`, `material`, `material_share`, `volume_m3`, `kg_co2e` |
| `GET /v1/assets/{baseAssetId}/groupings/{groupingId}/newest-quantities.csv` | The same CSV for the newest version that is tiled |
| `GET`/`PUT /v1/assets/{id}/carbon-factors` | `factors` of `{material, kgCo2ePerCubicMetre}`, replaced as a whole by `PUT`. `GET` also has the `materials` of the model and their `cubicMetres` |
| `GET`/`PUT`/`DELETE /v1/assets/{id}/schedule` | `PUT` takes a Microsoft Project XML or Primavera XER file as the body, up to 50 MB, with its name in `?fileName=`. `GET` answers `schedule`, with `fileName` and `tasks`, and `links` |
| `PUT /v1/assets/{id}/schedule/links` | Replaces `{taskCodeProperty, filters}`. An element belongs to the tasks whose `code` equals its `taskCodeProperty`, and to the `taskId` of each `{taskId, filter}` it matches |
| `GET /v1/assets/{id}/schedule/elements` | `elementsByTask`, `tasksWithoutElements`, `elementsWithoutTask`, and `missingTaskIds`, the tasks that have a filter but are not in the schedule |
| `GET /v1/assets/{id}/clash-tests` | `baseAssetId` and `items`, the saved clash tests, each with its `run` on this version: `status`, `createdAt`, `secondAssetId` and `error` |
| `PUT`/`DELETE /v1/assets/{id}/clash-tests/{testId}` | Saves `{name, first, second, overlapToleranceMetres, clearanceMetres, includeTouching}` under a UUID the caller picks, or removes it. `first` is `{filter}` and `second` is `{baseAssetId, filter}`. A `null` filter is every element, a `null` `baseAssetId` the same model |
| `POST /v1/assets/{id}/clash-tests/{testId}/run` | Starts the test on this version and answers 202 |
| `GET /v1/assets/{id}/clash-tests/{testId}/clashes` | The pairs the last run found: `first`, `second`, `kind`, `metres`, `position` and `accepted` |
| `PUT`/`DELETE /v1/assets/{id}/clash-tests/{testId}/accepted/{elementId}/{elementId}` | Accepts a pair, or opens it again |
| `GET /api/v1/combined-models` | `items`, your combined models by name, each with an `id`, a `name` and `models` of `{baseAssetId, newest, otherVersionIds}`. `newest` is the `id`, `name` and `tileKey` of the newest tiled version, or `null` without one. With `?tile_key=`, once for each model, it needs no account and answers the combined models whose every model has its key there |
| `PUT`/`DELETE /api/v1/combined-models/{combinedModelId}` | Saves `{name, modelIds}` under a UUID the caller picks, or removes it. `modelIds` are 1 to 50 models, any version of each, in the order to list them |
| `GET /api/v1/combined-models/{combinedModelId}/groupings` | `items`, the groupings saved for all models of a combined model |
| `PUT`/`DELETE /api/v1/combined-models/{combinedModelId}/groupings/{groupingId}` | Saves `{name, groups}` under a UUID the caller picks, or removes it |
| `GET /api/v1/combined-models/{combinedModelId}/groupings/{groupingId}/quantities` | `models`, each with `baseAssetId`, `name` and the `quantities` of its newest tiled version, in the form a single model answers. A model that cannot be measured has `null` there and the reason in `notMeasuredBecause` |
| `GET /api/v1/combined-models/{combinedModelId}/groupings/{groupingId}/quantities.csv` | The rows of every model in one CSV, with `model` and `model_id` before the columns of a single model's CSV |
| `GET`/`PUT`/`DELETE /api/v1/combined-models/{combinedModelId}/schedule`, `PUT .../schedule/links` | One schedule and its links for all models of a combined model, in the form a single model takes and answers |
| `GET /api/v1/combined-models/{combinedModelId}/schedule/elements` | `models`, each with `baseAssetId`, `assetId` and `name` of its newest tiled version, and `linked` with its `elementsByTask` and `elementsWithoutTask`, or `null` with the reason in `notLinkedBecause`. `tasksWithoutElements` and `missingTaskIds` are for all models together |
| `GET /v1/assets/{id}/tree/children?nodeKey=` | Children of a node in the spatial tree |
| `GET /v1/assets/{id}/tree/parents?elementId=` | The path from the root to an element |

- Property keys are `Pset_WallCommon.FireRating` and `Qto_WallBaseQuantities.Length` for property and quantity sets, and `Type.Name`, `Type.Class`, `Type.GlobalId`, `Spatial.Storey`, `Element.Tag` and `Material[0].Name` for the rest. An element inherits its type's sets and its own value wins
- `PUT .../properties` takes `{ "key", "value" }` and writes that value into the existing `IfcPropertySingleValue` or quantity in the IFC, and into the same sqlite row. When other elements share that value or its set, the value is written into copies only this element uses, and the other elements keep the old value. An editor or admin who may modify the asset can change any property on it. A viewer cannot. The write refuses a derived value, a value defined on the element's type, a missing property, and a value whose kind does not match the stored one. Geometry stays as it is, and the asset is not re-tiled
- An IFC large enough that one geometry read, at ten times the file size, would pass the job's memory is split into smaller IFC files before it is meshed. A wall stays with its opening and door. Each file is tiled on its own, and a model that fits one read still uses one tileset
- An `IfcBuildingStorey` carries `baseHeight` in `tree/children` and `elements/{elementId}`: metres above the WGS84 ellipsoid, the frame of `location.center.height`. It is the origin of the storey's `ObjectPlacement`, resolved through every `IfcLocalPlacement` it is relative to and converted from the project length unit, then placed on the ellipsoid the way the model's meshes are, through the map conversion for a model whose vertices are each moved through it. IFC makes `Elevation` informational and the placement authoritative, so neither `Elevation` nor the building's `ElevationOfRefHeight` moves it. A storey with no `ObjectPlacement` takes its `Elevation` above the origin of its building's placement, and `property-index` counts it under `storey_height_from_elevation`. A storey with no placement and no `Elevation` or no building counts under `storey_without_height`, one whose placement does not resolve counts under `unresolved_storey_placement`, one with no placement whose building's placement does not resolve counts under `unresolved_building_placement`, and none of these has a `baseHeight`. No other element has one
- `ecef`, `snap` and the `elements/properties` routes answer without `/v1` as well. Ion's API description has the property routes there, and CesiumJS 1.148.1 calls `ecef` and `snap` there
- `elements/properties` and `elements/properties/{key}` take `limit`, up to 1000, and `page`, with `next` and `prev` in the `Link` header. They take `top` and `continuationToken` instead, as `elements/properties/values` does, the form CesiumJS's `listProperties` and `listPropertyValues` send. A key no element has answers 400. A number stored with two units is one value on `{key}` and two on `values`
- `filter` is JSON with `$and`, `$or`, `$eq`, `$ne`, `$in`, `$like`, `$gt`, `$gte`, `$lt` and `$lte`, under Ion's limits of 100 clauses and 65536 characters. `@label`, `@classFullName`, `@id` and `@storey` filter on those fields. Any other operator or `@` field answers 400 naming it
- A query running longer than 10 seconds answers 422
- A grouping belongs to the model and applies to each of its versions. An element counts in the first group whose `filter` it matches, and only elements with a mesh count. A volume is computed from the shape at tiling, with openings cut out, in cubic metres. A shape that is not closed has none and counts in `elementsWithoutVolume`. A model has up to 100 groupings of up to 100 groups. A model tiled before volumes were stored answers 409 `ELEMENT_STORE_OUTDATED`
- Carbon factors belong to the model, are matched to the exact material name, and are in kg CO2e per cubic metre. None ship with tiletopia. `kgCo2e` counts only `cubicMetresWithFactor`, so volume with no material, no factor or no known split between materials is not in it. A factor can be negative, as for stored carbon in timber
- `quantities.csv` splits the volume of an element with several materials by layer thickness, or by the fractions of its constituents. Without either, it has one row with every material name and an empty `material_share`. `volume_m3` is empty for a shape that is not closed. The model's tile key does not open it. Power BI and Excel read it with an API key that has `assets:read`, in the `X-Api-Key` header or as `access_token` in the URL
- `newest-quantities.csv` takes the `baseAssetId` from the groupings list, and works after the first version is deleted. A version that is still tiling or failed is skipped. A key limited to certain assets reads only the versions it lists
- A schedule and its links belong to the model and apply to each of its versions. A new upload replaces the schedule and keeps the links. A task's `id` is the activity code in an XER and the `UID` in a Project XML, and its `code` is the activity code or the `WBS`. The planned dates of a Project XML come from its first baseline when it has one. A file with several projects and an `.mpp` answer 400
- A clash test belongs to the model and applies to each of its versions. An accepted pair stays accepted on the next version, matched by the two IFC ids. `overlap` is an overlap deeper than `overlapToleranceMetres`, `clearance` a gap smaller than `clearanceMetres`, and `metres` is the depth or the gap. Elements less than a millimetre apart are left out unless `includeTouching` is set. Two models are compared in the coordinates of their files, the second one in its newest tiled version, and a run on models that lie apart ends in `ERROR`. A run takes up to 20,000 clashes, and saving a test deletes its runs. A guest with the model's `tile_key` reads the tests and their clashes, with the names of the second model's elements
- A combined model is a list of models that are viewed as one building, such as the architecture, structure and services. Each model stays its own upload with its own versions. A model leaves the list when its last version is deleted, the list goes with its last model, and deleting a combined model keeps its models
- A caller with the `tile_key` of every model of a combined model, each as its own `tile_key` parameter, reads its groupings, their `quantities`, its schedule and `schedule/elements` without an account. The answers are for the versions those keys belong to, not for newer ones. If one key is missing or was replaced, all of them are refused. The keys do not open the CSV and change nothing
- A grouping of a combined model applies to every model in it, and is apart from the groupings of each model. Carbon factors stay with each model. `model_id` is the `baseAssetId`, the same for every version. A model that is not tiled, came from Revit or was tiled before volumes were stored has one row in the CSV with `Not measured` as its `group`. The CSV opens with an API key that has `assets:read`, and a key limited to certain assets measures only those
- A schedule of a combined model is apart from the schedules of its models. Its links apply to every model in it, and two models can have elements with the same id, so the elements are answered per model
- A numeric value stays in the unit the file wrote, and `units` on an aggregation lists every symbol it summed
- The `GET` routes and `snap` take `Authorization: Bearer <jwt>` from the asset's owner or an admin, or an [access token](#access-tokens) with `assets:read`. The `GET` routes under `/v1/assets/{id}/elements` and `/tree` also take the asset's `tile_key`, so a map shared with someone who has no account shows the model's tree and properties, see [Access](#access). The `PUT` takes the JWT only. Another caller gets the same 404 as a missing asset
- A LandXML has a store too, with one element per TIN surface. Its `ifcClass` is `TinSurface`, and its `id` and `label` are the surface's name. It has no properties, storeys or volumes, and clash tests, sections and edits refuse it
- An asset with no store, which is anything but an IFC or a LandXML that finished tiling, answers 404 with code `ASSET_HAS_NO_ELEMENT_STORE`

CesiumJS 1.148.1's `IonAssetElementService.fromAssetId` sends `Ion.defaultAccessToken` in the query string, so it needs an access token. With a JWT, build the service from a `Resource` that has the header:

```js
const resource = new Cesium.Resource({
  url: `${origin}/v1/assets/${assetId}/`,
  headers: { Authorization: `Bearer ${jwt}` },
});
const elements = new Cesium.IonAssetElementService({ assetId, resource });
```

#### Snapping

`snap` is Ion's experimental route, and CesiumJS 1.148.1's `IonSnapService` calls it:

```js
const options = { server: `${origin}/`, accessToken };
const snapper = await Cesium.IonSnapService.fromAssetId(assetId, options);
const snap = await snapper.snap({
  elementId: encodeURIComponent(feature.getProperty("asset_id")),
  testPoint: scene.pickPosition(cursor),
  camera: scene.camera,
  canvasWidth: scene.canvas.clientWidth,
  canvasHeight: scene.canvas.clientHeight,
});
```

An IFC's solids reach the server as triangles, and the tiling job stores each element's triangles and edges in `elements.sqlite`. So the words mean this here:

- An edge is a line where two faces meet at 30° or more, or where a face ends. A triangle's side inside a flat face is no edge, and neither is a fold under 30°, which is how a curved face is drawn. Straight pieces in a row are one edge from corner to corner. Points closer than 0.1 mm are one point
- An arc is three or more pieces in a row, each turning by less than 30°, whose ends lie on one circle within 0.1 mm
- A circle under 1 m in radius is drawn with eight sides, which are eight edges. They lie up to 8 percent of the radius inside the circle

| `snapMode` | Snaps to |
|---|---|
| 1, nearest, the default | The nearest edge within `snapAperture`, otherwise the surface |
| 2, key point | The nearest end or middle of any edge of the element. A full circle has none |
| 4, midpoint | The middle of the nearest edge, halfway along an arc. A full circle has none |
| 8, centre | The centre of the arc within `snapAperture`, or of the polygon with five or more equal sides that a small circle is drawn as. Otherwise the centre of area of the flat face at the point |
| 32, bisector | Halfway along the whole line of edges that go on into each other with turns under 30° |
| 64, intersection | The nearest place where another edge of the same element meets or crosses the nearest edge |

16, origin, answers 400, because triangles have no origin, and so does any other number. The request has one element, so an intersection with another element cannot be asked for.

- `testPoint` is the cursor and `closePoint`, by default the same, is the point distances are measured from. `worldToView` goes from the model's metres, the frame `ecef` maps to ECEF, to pixels, as four rows. With it, `snapAperture` is in pixels, and an edge behind the element's own faces is left out. An edge behind another element is not, because the server reads one element. Without it, or with the identity, `snapAperture` is in metres. Without `snapAperture` any distance is near enough
- The answer has `snapPoint`, `hitPoint`, `normal` in the model's frame, and `geomType`, `parentGeomType` and `heat` in iTwin.js's numbers. `geomType` is 2 for a straight edge, 4 for an arc and 5 for the surface. `heat` is 2 when `snapPoint` is within the aperture and 1 when it is not. `curve` is `{lineSegment: [start, end]}` or `{arc: {center, radius, start, middle, end}}`, with points in degrees
- An element without geometry, one farther than the aperture, or a mode with no point on it answers 400 with `No snap possible` in the message, which CesiumJS turns into `undefined`
- After an [edit](#model-coordination) a snap answers the geometry its preview draws. An edit whose element is too large for a preview keeps the old geometry until the next tiling
- Each snap counts as a request against an access token's rate limit, so a page that snaps on every mouse move needs `pro` or `enterprise`

### Model coordination

A re-upload with `base_asset_id` on `POST /api/v1/assets`, or `options.baseAssetId` with `existingFileBehavior: KEEP` under `BIM_CAD` on `POST /v1/assets`, creates a new asset that is the model's next version, with its own tiles and element store.

| Route | Answers |
|---|---|
| `GET /v1/assets/{id}/tileset-revisions` | The model's versions, newest first |
| `POST /v1/assets/compare` | Queues a comparison of two versions and answers its `CHANGE_DETECTION` report |
| `GET /v1/assets/{id}/change-reports` | Reports naming this version |
| `GET /v1/change-reports/{id}` | A report's status and counts |
| `GET /v1/change-reports/{id}/changes?kind=` | Added, removed and changed elements, with changed property keys and geometry flags |
| `POST /v1/assets/{id}/bcf/import` | Stores the topics of a BCF 3.0 zip and reports unknown element ids by count |
| `GET /v1/assets/{id}/bcf/export` | The model's topics as a BCF 3.0 zip |
| `GET /v1/assets/{id}/bcf/topics` | Topic summaries |
| `GET`/`PUT`/`DELETE /v1/assets/{id}/bcf/topics/{guid}` | One topic |
| `GET /v1/assets/{id}/bcf/topics/{guid}/viewpoints/{viewpointGuid}/snapshot` | A viewpoint's snapshot |
| `POST /v1/assets/{id}/bcf/topics/{guid}/documents` | Attaches a file, multipart fields `file` and an optional `description`, up to 64 MiB |
| `GET`/`DELETE /v1/assets/{id}/bcf/topics/{guid}/documents/{documentGuid}` | One attached file |
| `GET /v1/assets/{id}/dxf` | ASCII DXF R2000 (`AC1015`) with `$INSUNITS` metres. `cutHeight` writes `3DFACE` clipped at or below that height. `axis` and `position` write the IFC section's closed rings as `LWPOLYLINE`, and are refused together with `cutHeight` |
| `GET /v1/assets/{id}/section?axis=&position=` | Each IFC element's cross-section on the plane where `axis` (`x`, `y` or `z`) equals `position` in metres |
| `POST /v1/assets/{id}/ids` | Checks the model's IFC against the `.ids` file in the multipart field `file` and answers 202 `{"status": "running"}` |
| `GET /v1/assets/{id}/ids` | The last check: `idsFileName`, `status` (`running`, `done` or `failed`), `checkedAt`, `error` and `report` |

- A model keeps its newest 5 `ready` versions and at most 20 GiB across them, checked when a tiling job on a version succeeds. The newest `ready` version always stays, and an unfinished version is left alone. Older versions and the reports comparing them are deleted, with an `asset.deleted` webhook
- Topics belong to the model and stay until its last version is deleted. A BCF zip is unpacked under the limits of an Ion zip upload. A document type declaration, a version other than 3.0 or a file name leaving its topic folder answers 400 and stores nothing. An import whose snapshots cannot be written answers 500 and stores no topic
- A new version takes the base asset's owner, and a version of an asset with no owner has none
- Attached files are in the BCF zip as BCF 3.0 documents. `PUT` on a topic does not change them.
- BCF documents no topic refers to, internal BIM snippets and viewpoint bitmaps are counted in the import's answer and not stored, so an export lacks them
- A geometry change is a hash of an element's triangles rounded to the millimetre, so a re-export reordering them reads as changed. A version whose element store was built before these hashes were stored answers 409 `ELEMENT_STORE_OUTDATED` to `compare`, and a re-tile rebuilds it
- A report's `percentComplete` is 0 before it starts and on `ERROR`, 100 at `COMPLETE`, and absent while it runs. A report whose status cannot be written goes to `ERROR` naming the failed write, so `compare` can replace it
- A DXF export reads the upload again, and its coordinates are metres in the tileset's local frame, the one `root.transform` maps to ECEF, z up. An IFC tiled with each vertex moved through its map conversion is exported with the same vertices. `cutHeight` clips the model's faces. `axis` and `position` are the same pair `GET /v1/assets/{id}/section` takes, and the file is one closed `LWPOLYLINE` per ring on layer 0,. Each polyline sits at the cut: its elevation (group 38) is `position` and its extrusion (group 210) is +x, +y or +z. Its vertices are x and y for a z cut, y and z for an x cut, and minus x and z for a y cut, so both elevations are drawn with height up as seen from the positive side, the layout `GET /v1/assets/{id}/drawing` uses too. The first point is not repeated. A chain that does not close is left out. An empty section answers 400. A source other than a tiled IFC answers 404 `ASSET_HAS_NO_MESH_SOURCE` on that pair, the same answer as the section route. `cutHeight` with `axis` or `position` answers 400. `LWPOLYLINE` entities are left out of a mesh read, so a section export is not a mesh upload
- A section answers `{"axis", "position", "openChainsDropped", "polygons": [{"elementId", "ifcClass", "rings"}]}`, with the element's GlobalId, its IFC class or null, and rings of `[x, y, z]` points not closed by repeating the first. A plane given by `nx`, `ny`, `nz` and `offset` instead of `axis` and `position` adds `normal` and `offset` to the answer, scaled so the normal has length 1. Its `axis` is the normal's largest component and its `position` is that `offset`. A plane together with `axis` or `position` answers 400. The first ring is the outer boundary and later rings are holes, found by containment. Coordinates are metres in the tileset's local frame, the one `root.transform` maps to ECEF, z up, so a model tiled with each vertex moved through its map conversion is cut in that frame too. A vertex within 0.1 mm of the plane counts as on it, and a plane level with a face cuts that face's outline, whichever side of it the solid is on. So a plane level with the bottom of a storey's walls cuts them, and so does one level with their top. Cut ends within 0.1 mm are welded into rings, and a chain that does not close, such as the cut of an open surface, is counted in `openChainsDropped` and left out. A missing or unknown `axis` or a `position` that is not a finite number answers 400. An asset that is not a tiled IFC answers 404 `ASSET_HAS_NO_MESH_SOURCE`. Each request reads the IFC's geometry again, the same read a tiling job starts with, so a section of a large model is slow. The section, drawing, DXF, alignment, element volume and edit routes read a model in batches of a third of 1 GiB, as the tiling job does, so a model of any size that tiles is answered. A drawing of a model in more than one batch reads it twice. An answer past its limit is 422 `MODEL_TOO_LARGE`: 4,000,000 section points, 3,000,000 drawing edges or lines, 4 GiB of DXF faces, or a third of 1 GiB of triangles for one element
- `GET /v1/assets/{id}/alignments` answers `lengthUnitMetres`, `alignments` and `unreadable`. Each alignment has `stations`, points sampled along its curve, and `namedStations`, the referents nested in it. A named station has `name`, `distance` in metres in plan from the start of the curve, `value`, its `Pset_Stationing.Station` in metres, and `valuesDecrease`, true when `HasIncreasingStation` is false on it or on one before it. `distance` is null when the file places it by anything but a length along a curve, and `value` when it has none
- `GET /v1/assets/{id}/earthworks` compares a design, from the asset in the path, with the existing ground. The design is the elements that match `filter`. `side` is `top` or `bottom`, the side of the elements that is the design surface: `bottom` for the ground under a pavement, `top` for the surface of a fill. In place of `filter` and `side`, `surface` is the id of a TIN surface when the asset is a LandXML. When the asset is a terrain, the whole terrain is the design and none of the three is sent. The ground is `terrain`, the id of an uploaded terrain asset, or `ground`, the id of a LandXML asset, with `groundSurface`, the id of its surface. Design and ground can be surfaces of one LandXML. So `GET /v1/assets/{new survey}/earthworks?terrain={old survey}` is what changed between two surveys. It answers `cellMetres` and `total` with `cutCubicMetres`, `fillCubicMetres`, `netCubicMetres` (fill minus cut), `squareMetres` and `squareMetresWithoutGround`. `groundSquareMetresWithoutDesign` is the area of the ground that the design does not cover, all of it, so an old survey much larger than the new one gives a large number. It is `null` for a design chosen with `filter`. `verticalCrsWarning` is a sentence for the user when the heights of the two may not be comparable, and `null` otherwise. The volumes are answered with it too. `alignment`, an `expressId` of the alignments route, and `interval` in metres, 1 or more, of an IFC design, add `intervals` along the alignment and `pastTheEnds` for the design before its start and after its end. `image` is a PNG in `pngBase64` between `west`, `south`, `east` and `north` in degrees, red for cut and blue for fill, darkest at `darkestMetres`, and transparent where there is no design or no ground. `earthworks.csv` has a row per interval, without the warning
- Earthworks volumes are summed over square cells in plan, 0.1 m wide and wider above 20,000 m², so that there are about 2,000,000 of them. The area is that of the design, or of the LandXML surface under a terrain, and between two terrains that of the bounds they share. `cellMetres` is the width used, 0.7 m for 1 km². Volumes are on the ground, not on the grid of the CRS, so they differ from those of software that computes in grid coordinates by the square of the grid scale: 0.04 percent for a site 134 km from the central meridian of a UTM zone. Heights of a terrain come from the uploaded file, not from its tiles. At the center of each square the height of each terrain is interpolated between the four nearest cells of its own file, in its own CRS, then converted to metres above the ellipsoid, so cell sizes, CRSs and height units can differ. Design where the file has no ground counts in `squareMetresWithoutGround` and adds no volume. A void counts as no ground, although the terrain job fills it. A design and a ground with no common area answer 400. Side slopes count only when the model has them as elements. Both heights are above the WGS84 ellipsoid, so a wrong or missing vertical CRS in either file moves the whole result: 1 m over 10,000 m² is 10,000 m³. When only one of the two names a vertical CRS, the volume can be off by the height of the geoid, tens of metres in most places, and `verticalCrsWarning` has which one and what to do. Two different vertical CRSs are both converted and give no warning. A terrain names one in its file or with `height_reference`, and a unit of heights alone does not count. A LandXML names one in the `crs` that places it, and an IFC in the CRS of its map conversion. A vertical datum beside a CRS without heights does not count, because the heights are not converted from it. The warning also comes when a LandXML or IFC lacks its geoid grid, unless the other lacks the grid of the same vertical CRS, and when only some files of a terrain name a vertical CRS. There is none when neither names one, so check two such surveys yourself, and none for an IFC or LandXML placed by `longitude` and `latitude` or an IFC placed by its `IfcSite`. `height_reference` on the upload replaces a wrong one. Then look at ground that did not change, such as a road: `image` is white there when the two surveys agree. A GeoTIFF is read in its tiles or strips, a third of 1 GiB of them at a time, and one tile or strip of more than 22,369,621 cells answers 422. So two surveys of 20,000 by 20,000 cells can be compared, but one file of that size is refused by the terrain job with `dem_too_large`: raise `TILETOPIA_MEMORY_LIMIT_MIB`, or send the survey as smaller files in one Ion upload. An `.asc`, `.flt` or `.img` is read whole and answers 422 past that memory. The global terrain is refused, and a model converted from Revit answers 409
- An IDS check runs [IfcOpenShell's ifctester](https://docs.ifcopenshell.org/ifctester.html) in the `sidecars/ids-check` service, which `TILETOPIA_IDS_CHECK_URL` names. Unset, `POST /v1/assets/{id}/ids` answers 503 `IDS_CHECK_UNAVAILABLE` and stores no row. The sidecar reads the upload and the IDS file from this server's data directory, so it must mount the same directory at `/data`. One check runs in the sidecar at a time across all assets, and the others wait in the order they were sent, still `running`
- An `.ifc` or `.ifczip` upload can include the IDS file in the multipart field `ids`. It is stored as `ids/specification.ids` with the original file name in `ids/file-name`, and the check starts when the tiling job sets the asset `ready`. A new version with no `ids` field is checked against the newest earlier version's stored file, copied onto the new asset before older version directories are removed. With `TILETOPIA_IDS_CHECK_URL` unset, that check is stored `failed` and its error names the variable
- The IDS file is up to 16 MiB and must end in `.ids`, and a larger body answers 400. An `ids` field longer than 16 MiB answers 400 before a job starts. The asset must be `ready` (409 `ASSET_NOT_READY`), its source must be an `.ifc` or `.ifczip` (409 `ASSET_NOT_IFC`) and still on disk (404 `ASSET_HAS_NO_IFC_SOURCE`). A `POST` while a check of the asset runs answers 409 `IDS_CHECK_RUNNING`, and a new check replaces the last one
- `report` is the output of ifctester's JSON reporter as the sidecar wrote it, present when `status` is `done`. `checkedAt` is when the check ended, null while it runs. A failed check has the sidecar's error in `error`, such as an IDS file that does not validate against the IDS 1.0 schema. A check running when the server stops reads `failed` at the next `serve`. An asset never checked answers 404 `IDS_NOT_CHECKED`. Deleting the asset deletes its IDS file and report
- Every route needs `Authorization: Bearer <jwt>` from the asset's owner or an admin, and another caller gets the same 404 as a missing asset. Any valid token reaches an asset with no owner

### MCP server

`/mcp` is a [Model Context Protocol](https://modelcontextprotocol.io/specification/2026-07-28) server over streamable HTTP, so an assistant can find assets, follow tiling jobs and query IFC elements. It answers protocol version 2026-07-28, and the earlier versions that start with `initialize`. It keeps no session.

```bash
claude mcp add --transport http tiletopia https://tiles.example.com/mcp \
  --header "Authorization: Bearer $TILETOPIA_TOKEN"
```

The bearer token is a login JWT or an [access token](#access-tokens). Each tool call is sent through this server's REST routes with that token, so [Access](#access) applies as written there, and a tool that changes something is in the audit trail under the caller's name. A login JWT ends after 24 hours. An access token with the `assets:list` and `assets:read` scopes reads assets and elements, no tool changes anything with one, and each tool call counts as two or more requests against its limit. There is no OAuth sign-in, so a client that takes only OAuth cannot connect.

| Tools | |
|---|---|
| `list_assets`, `search_assets`, `get_asset`, `get_tileset` | Assets and the root of a tileset |
| `wait_for_asset`, `list_asset_jobs`, `get_job` | Tiling status |
| `list_asset_elements`, `get_asset_element`, `search_elements`, `aggregate_asset_elements`, `list_asset_element_properties`, `list_asset_element_property_values` | Elements of an IFC |
| `list_tileset_revisions`, `list_change_reports`, `get_change_report`, `list_report_changes` | Versions of a model and what changed between them |
| `list_catalog` | Links to public datasets |
| `get_upload_instructions` | A curl command that uploads a file from the user's disk |
| `create_asset`, `compare_assets` | Write. `create_asset` takes a file of up to 256 KiB in the call |
| `start_tiling`, `delete_asset` | Write, and marked destructive |

- Text from uploaded files and from other people reaches the model through these tools: asset names, element labels, property values and job errors. It is untrusted, and a file can contain a sentence written as an instruction. Every answer has it under `untrustedData`, next to a notice that it is data. That does not stop a model from following it, so keep your client's confirmation on for the write tools, or connect with an access token, which cannot write here
- A list answers 25 items unless `limit` asks for up to 100. `search_elements` answers 50. A text over 500 characters is cut, and an answer over 40,000 bytes is an error that asks for less
- `wait_for_asset` waits up to 240 seconds a call
- `tile_key` is in no answer
- A request with an `Origin` header other than `TILETOPIA_ION_BASE_URL` answers 403, so a web page on another site cannot use the endpoint

### Not implemented

These exist in the code or answer on a route, and do not do what their names say:

| Subsystem | State |
|-----------|-------|
| DXF and DWG solids | A DXF or DWG upload with a known unit answers 201 whatever entities it holds. Its job leaves out the faces of a solid it cannot draw and names them in `error` |
| Global terrain below level 7 | `/api/v1/terrain/global/` answers levels 0 to 6 with the geoid surface and no relief, unless `TILETOPIA_GLOBAL_TERRAIN_COARSE_URL` names the file `tiletopia build-coarse-dem` writes |

The `gui/` globe extrudes OpenStreetMap building footprints in the browser from Overpass. That path does not use the server.

---

## Quick Start

### Build

The build needs a C++ compiler and `cmake`, and on x86-64 also `nasm`.

```bash
git clone https://github.com/GeoLang/tiletopia.git
cd tiletopia
cargo build --release                      # target/release/tiletopia
cargo build --release --bin tiletopia --features martin    # adds vector tilesets and /martin
```

### Tile a point cloud or a drawing

```bash
tiletopia tile --input scan.las --output ./tileset
tiletopia tile --input capture.ply --output ./splats --longitude 7.4 --latitude 43.7
tiletopia tile --input ./photomesh --output ./mesh --mesh-compression draco --texture-compression ktx2
tiletopia tile --input plan.dwg --output ./plan --longitude 7.4 --latitude 43.7 --units millimetres
```

`tile` reads point clouds, Gaussian splat captures, DXF and DWG drawings, and [reality capture meshes](#reality-capture-meshes): one `.obj`, `.gltf` or `.glb`, or a folder of them. A mesh takes `--longitude`, `--latitude` and `--height`, `--crs`, or a `metadata.xml`. `--units` names the unit of a drawing whose `$INSUNITS` is missing or 0. `--mesh-compression` and `--texture-compression` apply to meshes and drawings. Other meshes, IFC and vector files tile through the server's job queue.

### Start the server

```bash
TILETOPIA_ION_BASE_URL=http://localhost:3000 TILETOPIA_JWT_SECRET=$(openssl rand -hex 32) tiletopia serve --data-dir ./data --port 3000
```

- `TILETOPIA_MAGO_JAR`: path to the mago-3d-tiler jar, which tiles polygons that have a `height` attribute and KML that places models. The Docker image sets it. Outside the image, download `mago-3d-tiler-1.16.2.jar` from the Gaia3D releases, point this at it, and put a JDK 21 on `PATH`. Unset, those jobs fail naming the variable. Other vector files and meshes never need it.
- `TILETOPIA_MEMORY_LIMIT_MIB`: the memory limit of the server's container in MiB, 2048 by default and at least 1600, see [Tiling jobs](#tiling-jobs). Any other value refuses startup.
- `TILETOPIA_STORAGE_LIMIT_GIB`: the most one account stores in GiB, 10 by default, see [Storage limit](#storage-limit).
- `TILETOPIA_BUILDINGS_MODEL`: path to `panoptes-buildings-v2.onnx` from panoptes' release [weights-buildings-v2](https://github.com/GeoLang/panoptes/releases/tag/weights-buildings-v2), which turns on the raster op [`find_buildings`](#buildings-of-an-aerial-photo). `ORT_DYLIB_PATH` then has to name ONNX Runtime 1.20 or later. The Docker image sets both. A path that is not a file refuses startup. Unset, the op is not listed and answers 501.
- `TILETOPIA_CESIUM_DIR`: a CesiumJS `Build/Cesium` directory copied into every `offline_viewer` export. The Docker image sets it. Outside the image, unzip `Build/Cesium` from a [CesiumJS release](https://github.com/CesiumGS/cesium/releases), or run `pnpm --dir gui build` and use `gui/dist/cesium`.
- `TILETOPIA_NODEODM_URL`: base URL of the NodeODM server that reconstructs photo sets, see [Photo sets](#photo-sets). Unset, a zip upload answers 400 naming the variable. A value that is not a URL refuses startup.
- `TILETOPIA_NAVISWORKS_CONVERTER`: path to the `navisworks-to-ifc` program, which reads `.nwc` and `.nwd` uploads. The Docker image sets it. Outside the image, build it with the .NET 10 SDK: `dotnet publish converters/navisworks -c Release -r linux-x64 -o <folder>`. Unset, such an upload is refused. A path that is not a file refuses startup.
- `TILETOPIA_IDS_CHECK_URL`: base URL of the `sidecars/ids-check` service that checks IFC models against IDS files, see [Model coordination](#model-coordination). Unset, `POST /v1/assets/{id}/ids` answers 503 naming the variable. A value that is not a URL refuses startup, and so does a missing or empty `TILETOPIA_IDS_CHECK_TOKEN`. The sidecar mounts this server's data directory read-only at `/data` and listens on port 8000, and `docker compose up` runs both.
- `TILETOPIA_IDS_CHECK_TOKEN`: the shared secret sent to the IDS check sidecar as `Authorization: Bearer <token>`, required when `TILETOPIA_IDS_CHECK_URL` is set. Set the sidecar's `IDS_CHECK_TOKEN` to the same value, such as the output of `openssl rand -hex 32`. The sidecar does not start without `IDS_CHECK_TOKEN` and answers 401 to a `POST /check` without the matching header, so other containers on its network cannot read IDS reports of the files under `/data`. Its `GET /health` needs no token. `docker-compose.yml` passes `TILETOPIA_IDS_CHECK_TOKEN` from the environment to both, with a fixed local default.
- `TILETOPIA_PHOTOGRAMMETRY_TIMEOUT_SECS`: how long one reconstruction may run before its task is cancelled, 86400 by default. Time the task spends queued on the node does not count. A value that is not a whole number above 0 refuses startup.
- `TILETOPIA_PMTILES_DIR`: directory of PMTiles archives to serve under `/martin`. Each `*.pmtiles` file directly in it, subdirectories excluded, is registered under its filename stem: `basemap.pmtiles` answers at `/martin/basemap/{z}/{x}/{y}`. Unset serves nothing. A directory that cannot be read refuses startup, and a single archive that fails to open is logged and skipped. Needs the `martin` feature. These routes need a JWT like the rest of the API, so a tile client has to send a token.
- `TILETOPIA_ION_BASE_URL`: required. The origin the Ion-compat, WMTS and TMS endpoints write into the URLs they return. Set it to the address clients reach this server at, such as `https://tiles.example.com`. `http://localhost:3000` only works for clients on the same machine. A value that is unset, is not http or https, or has a path, query or trailing slash refuses startup, and the error names the value to use. A path breaks S3 Signature V4 on the Ion upload route.
- `TILETOPIA_MAX_USERS`: the most accounts the users table may hold before `/api/v1/auth/signup` answers 403 with `{"error": ...}`. Existing accounts log in as before. Unset leaves signup open.
- `TILETOPIA_SIGNUPS_PER_HOUR`: signups accepted in the last hour across everyone, counted from account creation times. Past it signup answers 429. Unset is no limit.
- `TILETOPIA_SIGNUPS_PER_ADDRESS_PER_HOUR`: signups accepted in the last hour from one client address, the same address the login lockout uses. Checked before `TILETOPIA_SIGNUPS_PER_HOUR`, and past it signup answers 429. Unset is no limit. Behind a proxy set `TILETOPIA_TRUSTED_PROXY_HOPS`, or every signup counts against the proxy's address. The address is stored with the account and cleared by the first signup after it is an hour old.
- `TILETOPIA_LOGIN_LOCKOUT_FAILURES`: consecutive failed logins from one client address that lock an account for that address, 10 by default, `0` for no lockout. A locked address answers 429 to every login for that account, the right password included, until `TILETOPIA_LOGIN_LOCKOUT_MINUTES` pass, 15 by default. Logins from other addresses are not affected. The account locks for every address after 20 times that many failures, so a stranger has to fail from 20 addresses before the owner is refused. A successful login resets both counts for that address.
- `TILETOPIA_TRUSTED_PROXY_HOPS`: how many proxies in front of tiletopia append to `X-Forwarded-For`. The client address is the entry that many places from the right, the one the outermost trusted proxy appended. Unset or `0` uses the TCP peer. Behind CloudFront, the load balancer and the platform proxy it is 3.

The signup and lockout limits are counted from the users table, so a restart resets none of them. A value that is not a whole number refuses startup.

### Docker

Tagged releases publish `ghcr.io/geolang/tiletopia`, built with the `martin` feature and carrying manby, mago-3d-tiler and CesiumJS:

```bash
docker run -p 3000:3000 -e TILETOPIA_ION_BASE_URL=http://localhost:3000 -e TILETOPIA_JWT_SECRET=$(openssl rand -hex 32) -v /path/to/data:/data ghcr.io/geolang/tiletopia
```

The current release workflow builds the IDS check sidecar as
`ghcr.io/geolang/tiletopia-ids-check` with the same tag as the server.

### Try a point-cloud upload

Start the `tiletopia-demo` container from the [README](../README.md#quick-start).
Create a local demo account, promote it to editor, and tile four UTM points.
The example uses `curl` and `jq`.

```sh
api=http://127.0.0.1:3000/api/v1
curl -fsS "$api/auth/signup" -H 'Content-Type: application/json' \
  --data '{"name":"Demo editor","email":"demo@example.test","password":"tiletopia-demo-local"}' >/dev/null
docker exec tiletopia-demo tiletopia set-role demo@example.test editor --data-dir /data
token=$(curl -fsS "$api/auth/login" -H 'Content-Type: application/json' \
  --data '{"email":"demo@example.test","password":"tiletopia-demo-local"}' | jq -er '.token')
cat > demo.ply <<'EOF'
ply
format ascii 1.0
element vertex 4
property float x
property float y
property float z
end_header
500000 4800000 10
500001 4800000 10
500000 4800001 11
500001 4800001 12
EOF
upload=$(curl -fsS "$api/assets" -H "Authorization: Bearer $token" \
  -F 'file=@demo.ply' -F 'crs=EPSG:32632')
asset_id=$(printf '%s\n' "$upload" | jq -er '.id')
curl -fsS --retry 8 --retry-all-errors --retry-delay 1 \
  -H "Authorization: Bearer $token" "$api/assets/$asset_id/tileset.json"
```

The final request returns the 3D Tiles descriptor once the job finishes.

### Try an imagery upload

From the checkout, with an editor token in
`token` and the server's API base in `api`, upload the test GeoTIFF and read
its TileJSON.

```sh
asset_id=$(curl -fsS "$api/assets" -H "Authorization: Bearer $token" \
  -F 'file=@crates/tiletopia-server/tests/fixtures/imagery_rgb_gdal_cog.tif' \
  -F 'asset_type=imagery' | jq -er '.id')
curl -fsS -H "Authorization: Bearer $token" "$api/assets/$asset_id/imagery/tilejson.json"
```

### Vector tilesets

`POST /api/v1/tilesets` takes a `.geojson`, `.geojson.gz`, `.fgb` or `.csv` file, answers 202, and builds it into one PMTiles archive with [manby](https://github.com/birkskyum/manby), which takes tippecanoe's options and makes the same tiles. The archive is served as a martin source named after the tileset id, so a ready tileset answers at `/martin/{id}/{z}/{x}/{y}` with its TileJSON at `/martin/{id}`. The tile URL in the TileJSON has the tileset's `tile_key`, which opens those tiles with no token. The `job_id` in the 202 is the tileset id, and a client polls `GET /api/v1/tilesets/{id}` until `status` leaves `building`. A failed build puts the tail of manby's stderr in `error`. Nothing rebuilds on its own, so re-uploading makes a new archive. These routes and `/martin` need the `martin` feature.

The build runs `manby -o {id}.pmtiles -l {stem} -zg --drop-densest-as-needed --threads=8 --memory-budget=1G`, with the layer name taken from the uploaded filename, and the row records the argv it ran. The upload streams to disk and takes a body up to 4 GiB, so a reverse proxy in front needs its own limit raised to match.

Outside the Docker image, put [manby](https://github.com/birkskyum/manby) on `PATH`:

```bash
cargo install --locked manby@0.2.20
```

- `TILETOPIA_TILESET_DIR`: where the built archives go, `<data-dir>/tilesets` when unset. Kept apart from `TILETOPIA_PMTILES_DIR` because these archives re-register from the database at startup, not from a directory scan.
- `TILETOPIA_TILESET_TIMEOUT_SECS`: how long one build may run before it is killed, 3600 by default.
- `TILETOPIA_TILESET_MEMORY_MB`: private memory the build may take, 8192 by default. A 2 GB GeoJSON of 15 million points takes 4750.
- `TILETOPIA_TILESET_DISK_MB`: largest single file the build may write, the archive included, 20480 by default.

### Imagery tiles

`POST /api/v1/assets` turns a georeferenced GeoTIFF, COG, JPEG, PNG, JPEG 2000, Erdas Imagine (`.img`), Arc/Info ASCII grid (`.asc`) or floating point raster (`.flt` with `.hdr`, zipped) into a tile layer. The last three need `asset_type=imagery` when they have one band, since a single band is a DEM otherwise.

- `GET /api/v1/assets/{id}/imagery/{z}/{x}/{y}.png` answers a 256 px web mercator tile. `?colors=440154,21918c,fde725` draws a layer of one grey or ramp band in 2 to 16 colours, from its lowest value to its highest. Other layers, and those uploaded with a `style`, keep theirs. Ground the image does not cover is transparent. Zooms run to 22, and past the image's own detail the tiles enlarge it
- `GET /api/v1/assets/{id}/imagery/tilejson.json` answers TileJSON 3.0 with the bounds, `minzoom` 0, a `maxzoom` matching the image's pixel size, and a root-relative tile URL
- `GET /v1/assets/{id}/endpoint` answers `externalType: URL_TEMPLATE` for an imagery asset, which `IonImageryProvider.fromAssetId` loads with the `Authorization` header described under [Cesium Ion compatibility](#cesium-ion-compatibility). Set `TILETOPIA_ION_BASE_URL` to the address clients reach, since the URL in that answer is absolute
- `GET /api/v1/assets/{id}/imagery/wmts?SERVICE=WMTS&REQUEST=GetCapabilities` and `GET /api/v1/assets/{id}/imagery/wmts/1.0.0/WMTSCapabilities.xml` answer OGC WMTS 1.0.0 capabilities for QGIS, ArcGIS Pro and other WMTS clients. The one layer is named after the asset id, in the `GoogleMapsCompatible` tile matrix set from zoom 0 to the TileJSON `maxzoom`, with `TileMatrixSetLimits` around the image. `REQUEST=GetTile` on the same URL answers the XYZ tile, and the RESTful `ResourceURL` is the XYZ route itself
- `GET /api/v1/assets/{id}/imagery/tms/tilemapresource.xml` answers an OSGeo TMS 1.0 TileMap with the `global-mercator` profile, and `tms/{z}/{x}/{y}.png` answers the XYZ tile with the row counted from the south. The `tms/` URL is meant for Cesium's `TileMapServiceImageryProvider`, and no CesiumJS run has loaded it yet

The WMTS and TMS documents carry absolute URLs built from `TILETOPIA_ION_BASE_URL` too. A WMTS `GetTile` outside the limits answers 400 with an OWS `TileOutOfRange` exception report, and a TMS tile outside them answers 404 with a `TileMapServerError`. The XYZ route still answers a transparent tile there.

All of these need the asset's key or its owner's token, see [Access](#access). A tiling request on one of these assets still fails, since it asks for 3D Tiles.

The `style` field of the upload is JSON with the colours of the tiles, and `asset_type=imagery` goes with it. Bands are counted from 1 and colours are `rrggbbaa`. A style that does not fit the file answers 400. It has one of these forms:

```json
{"kind": "values", "band": 1, "matching": "between", "colors": [[0, "73ffd900"], [2, "000050ff"]]}
{"kind": "stretch", "band": 1, "colors": ["000000ff", "ffffffff"]}
{"kind": "rgb", "channels": [{"band": 4, "low": 0, "high": 3000}, {"band": 3}, {"band": 2}]}
```

- `values` has a colour for each value. `matching` is `between` to mix the colours of the values around a cell, `up_to` for classes that end at their value, and `exact` for class numbers. A cell above the last class, or with no number of its own, is transparent. With `up_to` and `exact` the cells are never averaged, so such a file is stored again with overviews of its own unless it has a colour table
- `stretch` runs from the lowest value of the band to its highest, at equal distances
- `rgb` draws three bands. One without `low` and `high` runs over the range of its band, which is 0 to 255 for 8 bit samples
- `clear` with any of them is a list of `[low, high]` ranges that are transparent, such as `[[-9999, -9999]]`

A TIFF is placed by its GeoTIFF tags, and any CRS with an EPSG code that projicio knows is reprojected. A JPEG or PNG carries no georeferencing, so the upload is refused unless it has a `crs` field such as `EPSG:32632` and one of these:

- `bounds`: `west,south,east,north` in `crs` units
- `world_file`: the text of a `.jgw`, `.pgw` or `.tfw` file, north up and not rotated

The same fields place a TIFF with no usable tags, and they override tags it has. Every text field of `POST /api/v1/assets` holds 64 KiB of UTF-8 at most, and a longer one answers 400 naming it. On that route and `POST /api/v1/tilesets`, 4 MiB of a multipart body with no next field answers 400. That counts a preamble, field headers with no blank line, and a field name the route ignores.

A `.jp2` is placed by its GeoJP2 box, or else its GMLJP2 box, and the same fields override both. Boxes are read only up to the codestream, so boxes written after it count as absent, and so does a rotated grid. GMLJP2 puts its GML in an association box labelled `gml.data`, and GML in a plain XML box places nothing, as in GDAL. A `.j2k` has no boxes and always needs the fields. A file placed by none of these is refused.

An `.img`, `.asc` or `.flt` is read whole through geoplumb and stored as a deflate COG in its own sample type. It is placed by its own grid and the CRS in the `.img` or the `.prj` beside it, and `crs`, `bounds` and `world_file` override them. The file, 8 bytes a cell and the samples of every band are limited to 357,913,941 bytes together, which is 22.4 million cells of a `.flt`. A colour table in an `.img` is not applied, so a classified image is drawn in grey. An `.img` with its cells in an `.ige` file is refused, and one whose projection is stored without an ESRI WKT and on a datum other than WGS 84 needs the `crs` field.

Three bands or more are red, green and blue. One or two bands are grey. A TIFF with a colour table, such as a land cover map, is drawn in the colours of its table. Its values stay class numbers and are never averaged, so the raster ops and raster values read the classes. The next band is alpha when the TIFF's ExtraSamples tag or the JP2 channel definition box says so, and any other extra band is ignored. 8 bit samples are shown as they are, and other sample types stretch from the lowest to the highest value in the file's coarsest overview. `GDAL_NODATA` and NaN are transparent. A colour pixel is transparent only when every colour band is nodata, so a dark pixel with one band at a nodata of 0 stays visible.

A `.tif` that holds several bands becomes an `imagery` asset, and one that cannot be tiled is refused with the reason. So does one with a colour table. Any other single band `.tif` is a `terrain` asset with a quantized-mesh job and no imagery tiles, unless the upload sends `asset_type=imagery`. The `asset_type` field, `imagery` or `terrain`, overrides the band count. `world_file` or `bounds` on a `.tif` that ends up `terrain` answers 400, since the terrain job ignores them. A JPEG, PNG or JPEG 2000 file is always `imagery`, and any other `asset_type` on one answers 400. A file that is not a TIFF at all stays a `terrain` asset whose job fails naming the reason.

A tiled little-endian COG with deflate, LZW or no compression, and with a level no wider than 4096 px, is read in place. A TIFF with a colour table has to be such a file with square cells, and any other one is refused with the `gdalwarp` command that makes it one. Anything else is decoded once at upload into a deflate COG under `<data-dir>/{id}/imagery/`, in its own sample type. TIFFs decode one strip or tile at a time and PNGs one row at a time into a raw scratch file in the same directory, which is deleted once the COG is written, so memory stays flat as the image grows and the disk briefly holds about three times the decoded size. The limits are 65,535 pixels a side, 2 GiB of decoded samples, and 64 MiB for one TIFF strip or tile. JPEG 2000 decodes in windows of whole tile rows, each at most 64 MiB of 32 bit samples, under the same 65,535 pixel and 2 GiB limits. Its code-block tables are limited to 256 MiB, which an untiled image of 32 pixel code-blocks reaches near 36,000 pixels a side, and a file to 262,144 tile-parts. A file that is damaged or cut short is refused. 8 bit unsigned JPEG 2000 samples stay 8 bit, and any other precision up to 16 bits is stored as 16 bit and stretched. Palettes, subsampled components, mixed sample types and the sYCC, eYCC, CMYK and CIE Lab colour spaces are refused. JPEG and interlaced PNG decode whole, so they are limited to 119,304,647 decoded bytes, about 6300x6300 RGB. The decode takes one of the two slots the SRTM terrain builds share, each a third of the 1 GiB task, and waits while both are in use. Past a limit the upload is refused, naming the `gdal_translate` command that makes a COG this server can read. Tiles render on demand from the COG's overviews, through a geoplumb graph with a 64 MiB chunk cache for each of the 8 most recently opened layers. As many tiles are drawn at once as the server has cores. One that waits longer than two seconds answers 503.

A COG read in place has its internal mask applied. Any other TIFF with an internal transparency mask answers 400 naming the mask, because the decode path does not apply one. `gdal_translate -b 1 -b 2 -b 3 -b mask -colorinterp red,green,blue,alpha` turns it into an alpha band, which is served. An image that crosses the antimeridian is refused, so split it at 180 degrees first. An image around a pole is served as far as web mercator reaches, about 85 degrees.

### Raster ops

A raster op reads one raster asset of the caller, or the terrain of the elevation routes, and writes a new asset, which stays until you delete it. The new asset is private, with a tile key of its own.

```sh
curl -fsS -H "Authorization: Bearer $token" "$api/raster-ops"
curl -fsS -X POST -H "Authorization: Bearer $token" -H "Content-Type: application/json" "$api/raster-ops" \
  -d "{\"input\": {\"asset\": \"$asset_id\"}, \"op\": {\"kind\": \"slope\"}, \"name\": \"Slope\"}"
curl -fsS -H "Authorization: Bearer $token" "$api/jobs/$job_id"
curl -fsS -H "Authorization: Bearer $token" -o slope.tif "$api/assets/$result_id/raster.tif"
curl -fsS -X POST -H "Authorization: Bearer $token" -H "Content-Type: application/json" "$api/raster-ops" \
  -d "{\"input\": \"terrain\", \"region\": [7.6, 46.6, 7.7, 46.7], \"op\": {\"kind\": \"contours\", \"interval\": 50}}"
curl -fsS -H "Authorization: Bearer $token" -o contours.geojson "$api/assets/$contours_id/documents/doc.geojson"
```

`GET /api/v1/raster-ops` answers `{"ops": [...]}`, each op with its title, what it reads (`x-input`: `elevation`, `cost`, `raster` or `classes`), what it gives (`x-output`: `raster` or `features`), and the type, limits, unit (`x-unit`) and default of each setting as JSON Schema. A setting with `x-pick` is one of these, or a list of them when `x-pick` is on its `items`:

| `x-pick` | Value |
|---|---|
| `point` | a place, `[longitude, latitude]` |
| `raster` | another raster: the id of an imagery or terrain asset of the caller, or `"terrain"` when `x-values` is not `classes` |
| `polygons` | the coordinates of a GeoJSON MultiPolygon in longitude and latitude |
| `features` | `[{"value": 3.5, "geometry": {...}}]`, GeoJSON geometries in longitude and latitude |
| `class_features` | `[{"class": "forest", "geometry": {...}}]`, points and areas in longitude and latitude, the class as text |

A request takes at most 8 MiB, 16 other rasters and 100,000 corners. Another raster is checked like the input: one of another user answers 404. The result has the cells of the input. A server path, a URL or the name of a layer is in no setting.

| Field | Meaning |
|---|---|
| `input` | `{"asset": "<uuid>"}`, an imagery asset, or a terrain asset uploaded as one GeoTIFF. An imagery asset of several files works when they share one CRS. Or `"terrain"`, see below |
| `op` | `kind` and its settings |
| `region` | `[west, south, east, north]` in degrees. Optional for an asset, required for `"terrain"` |
| `cell_size` | optional, in metres, at least 0.001. The raster's own cells by default |
| `metres_per_height_unit` | optional, 0.3048 for a DEM in feet. A terrain asset's own unit by default. Refused with `"terrain"`, whose heights are in metres |
| `name` | optional name of the result |

An op that measures on the ground, and any op with a `cell_size`, runs in the raster's CRS when that is projected and in metres, and otherwise in the UTM zone at the middle of the area. The other ops keep the raster's cells.

The answer is 202 with the new asset, its `job_id`, and `grid` with the CRS, cell size, columns and rows. The job's `progress` stays 0 until it ends.

- An op with `x-output` `raster` gives an asset of type `imagery`. It has imagery tiles, and `GET /api/v1/assets/{id}/raster.tif` answers its values as a GeoTIFF, with ranges. That route needs the owner's token and does not open with the tile key, so a shared map does not give away every value. It works for every imagery asset of one file. The tiles of classes have one hue for each value, those of an 8 bit result are grey, and one band of any other result runs from blue at its lowest value to red at its highest.
- An op with `x-output` `features` gives an asset of type `geojson`, at `GET /api/v1/assets/{id}/documents/doc.geojson` in longitude and latitude. The owner's token and the tile key open it.

The numbers of a result are the `summary` in `imagery/tilejson.json` of a raster, and `documents/summary.json` of features. Both open with the token or the tile key. A summary is one of:

```json
{"kind": "classes", "areas": [{"value": 1.0, "name": "visible", "square_metres": 12000.0}], "other_square_metres": 0.0}
{"kind": "values", "bands": [{"lowest": 0.0, "highest": 61.2, "mean": 14.8}]}
{"kind": "features", "count": 1, "length_metres": 2031.4, "cost": 4100.2, "walking_seconds": null}
{"kind": "report", "values": [{"name": "Area", "value": 6030000.0, "unit": "m²"}], "notes": []}
{"kind": "height_change", "cut_cubic_metres": 1763.3, "fill_cubic_metres": 1822.6, "net_cubic_metres": 59.3,
 "lowered_square_metres": 5100.0, "raised_square_metres": 4900.0, "unchanged_square_metres": 210.0, "lowest": -2.1, "highest": 3.4}
{"kind": "class_statistics", "classes": [{"value": 10.0, "square_metres": 12000.0, "mean": 21.4, "lowest": 0.0, "highest": 61.2, "standard_deviation": 8.1, "sum": 256800.0}]}
{"kind": "objects", "count": 4762, "areas": [{"value": 1.0, "name": "field", "square_metres": 12000.0}], "training": {"classes": [], "right_share": 0.78, "notes": []}}
{"kind": "accuracy", "right_share": 0.75, "kappa": 0.71, "cells": 9825, "places": 393, "table": [[60, 40], [0, 50]],
 "classes": [{"name": "forest", "checked": 100, "mapped": 60, "precision": 1.0, "recall": 0.6}], "notes": []}
```

`land_cover` maps an image from places whose class is known, with a random forest of 100 trees over all bands. A class that is a whole number from 0 to 254 is the code in the raster when all are, and otherwise the names get 1, 2 and so on in alphabetical order. Its `classes` summary has a `training` with the examples and cells of each class, and `right_share`: every example is classified by a forest that has not seen it, so the share is not raised by cells beside each other. It is `null` for a class with one example. At most 5,000 cells of a class and 30,000 in all are used, drawn by a hash of the cell, so the same request gives the same map. `objects` cuts an image into polygons with `cells`, `square_metres`, `mean_b1` and `standard_deviation_b1` for each band, the segments of Orfeo ToolBox's `LargeScaleMeanShift`, and with `examples` each has a `class`.

`class_accuracy` reads a raster of classes and check places. A row of `table` is a class of the check places and a column one of the map, both in the order of `classes`. Precision is the share of the cells mapped as a class that are that class, and recall the share of a class that is mapped as it. Classes are matched by name when the raster came from `land_cover`, and by number otherwise. Cells that were examples of the map are left out and counted in `notes`, as long as the assets between the map and its image are there. Otherwise a note says that it is not known. Its GeoJSON has the check places with `class`, `on_the_map` and `result`.

`height_change` compares two surveys, the later one as `input` and the older one as `earlier`. Net is fill minus cut, as in `/v1/assets/{id}/earthworks`. Both measure on the ellipsoid. That route reads heights with their vertical CRS, and this op takes both heights as they are, so upload both surveys with heights above the same level. Its tiles are red for cut and blue for fill, darkest at the largest change, and clear where nothing changed.

`report` is that of `basin_report` and `curve_number_runoff`, with sentences in `notes` on what the numbers leave out. `areas` lists the 256 values with the largest areas, and `other_square_metres` is the rest. `color` is that of the tiles. `name` is there for `viewshed`, `geomorphon` and `flow_direction`, for `land_cover` with named examples, and for `sieve`, `most_common_class` and `reproject` of such a map, and `polygonize` gives it to each polygon. The tiles of `viewshed` are transparent where the ground is hidden. A band without a value is `null`. `cost` and `walking_seconds` are those of one path.

`"input": "terrain"` reads the heights that `/api/v1/elevation/point` answers: the DEM file of each one-degree cell under `<data-dir>/dem`, and the SRTM tile of a cell that has none. A cell of the result has the same height as a click on its centre, before a change of CRS. Files that are not on the server are downloaded before the POST answers and before the op takes a place in the queue, for 30 seconds at most and 16 files at most. A download that fails or takes longer answers 503, no job is made, and the files that did arrive are kept for the next try. A server with an empty `TILETOPIA_SRTM_BASE_URL` downloads nothing: cells with no DEM file are without a value then, and a region with no DEM file at all answers 400. An op reads the files within 100 cells of its region. Heights further out in another one-degree cell count as missing, as past the edge of a raster. That matters only for `geomorphon`, `mean_shift` and `fill_nodata`, which can look further.

An op with `x-input` `classes` reads codes that are not averaged at any cell size, whatever the overviews of the file have. Terrain has no classes, so such an op refuses it.

| Answer | When |
|---|---|
| 400 | the op, a setting or the input is not accepted. An op that needs more memory than the jobs have, may take over 1 minute, or writes over 16384 x 16384 values, also has `finest_cell_size`, the finest one in metres that fits, unless none does |
| 401, 403 | no valid token, or the caller is a viewer, or a tool token has no `tiletopia:raster-ops`. `tiletopia:write` does not open this route |
| 404 | the input is not the caller's |
| 409 | the input is not ready |
| 429 | 10 raster ops of the caller are waiting, a stopped one included. Or terrain is being downloaded for another op of the caller |
| 501 | the server does not run on Linux. Windows and macOS cannot limit the memory of an op. Or it has no model for `find_buildings` |
| 503 | the heights of the region could not be downloaded, or not in 30 seconds |
| 507 | the disk is nearly full |

Every refusal but the 403 has its reason in `error`.

The op runs in a child process of the server, killed when the job is cancelled, when it [gives way](#tiling-jobs) to another user's job, or after 3 minutes. It gets `PROJ_DATA` and no other variable of the server. It is also killed when the server ends. Its result ends at 4 GiB, or at the free disk less 1 GiB if that is smaller, and a run stops when less than 1 GiB of disk is free. Its private memory (`RLIMIT_DATA`) ends at the job's memory and a third, plus 64 MiB, 8 MiB for each processor and 2 MiB for each processor squared, for the thread stacks. A run past a limit fails its job.

An imagery upload whose cells are not square is drawn from a copy with repeated cells. `bandmath`, `reclassify`, `apply_constant`, `apply_function`, `cast`, `mask`, `pca`, `kmeans`, `land_cover`, `class_accuracy` and the ops that join rasters or shapes read that copy. The other ops compare neighbours, so they read the uploaded GeoTIFF, resampled onto square cells. When the upload was placed by the form's `bounds`, `world_file` or `crs`, or is not a GeoTIFF, or has several files, they answer 400 with the GDAL commands that make it square.

Most ops compute one strip after the other, so their memory grows with the columns of the result and with the bands, not with the rows. With the 1024 MiB one job gets by default, one band always fits, up to the 16384 columns of a square result. A file with blocks of 2048 cells a side or more, or without overviews, needs more, and is refused with the command that converts it. With 5 processors most of them are accepted for their time on 10,000 x 10,000 cells of one band. With blocks of 4096 cells a side the limit for `slope` is about 7,700 x 7,700, or 5,100 x 5,100 without overviews, and `gdal_translate -of COG` converts such a file.

These ops hold their whole area, so their memory grows with the cells. The sizes are those one job accepts by default with 5 processors:

| Op | Largest square |
|---|---|
| `flow_direction`, `flow_accumulation`, `watershed`, `stream_order`, `height_above_drainage`, `ls_factor` | about 3,500 cells a side |
| `walking_time`, `walking_path`, `cumulative_cost`, `least_cost_path` | about 4,500 |
| `flood_depth` | about 4,000 |
| `sieve` | about 3,300 |
| `proximity` | about 4,900 |
| `viewshed` over the whole square | about 3,000, for its time |
| `solar_energy` | about 1,700, for its time |
| `runoff` | about 450 for a storm of 10 minutes and 240 for one of an hour, for its time |

`contours` ends with an error when its lines have more than 500,000 points, `polygonize` past 300,000 and `objects` past 1,000,000, since that depends on the ground. `objects` also ends when the image falls into too many pieces before small ones are joined, 1.7 million with 5 bands.

With 5 processors `land_cover` is accepted up to about 4,100 x 4,100 cells of 5 bands, and `objects` with a radius of 5 up to about 3,000 x 3,000, both for their time.

### Buildings of an aerial photo

`{"kind": "find_buildings"}` is a raster op on an uploaded photo. It writes the outlines of buildings as GeoJSON, each with its `square_metres`. The result is a draft to correct by hand: on six test places in Switzerland, the Netherlands and New Zealand it found 56 % of 6,039 buildings. It joins houses that stand close together, and often misses sheds and dark roofs.

The first three bands have to be red, green and blue with 8 bits, in cells of 0.3 m or less. The most is 25 km². `smallest_square_metres`, 50 by default and at least 10, leaves out smaller results. `cell_size` is refused, since the model reads cells of 0.2 m.

The model is FLAIR-INC by IGN, 9 August 2024, under the Etalab Open Licence 2.0. It was made from photos of France. IGN started from an encoder trained on ImageNet, and the licence of those starting weights is not confirmed.

It runs as other raster ops do, except for these:

- The area is computed in parts of 1.6 km², saved in `<data-dir>/{asset_id}/building-parts` until the job ends. `progress` is the share of finished parts
- The job can [give way](#tiling-jobs) any number of times, always after the part in work. It and a server that restarts go on with the next part
- The limit of 1 minute does not apply. 1 km² took 30 seconds on four processors of an ARM server. A part that takes over 3 minutes fails the job
- One runs for each user at a time. The user's other jobs do not wait for it
- It takes 1024 MiB of the memory for jobs

### Raster values

Two routes read the cells of one raster at full resolution. They store nothing. Any signed in user can use them on their own assets, also a viewer, and a tool token needs `tiletopia:read`. `raster` is `{"asset": "<uuid>"}` or `"terrain"`, with the assets and the terrain that a [raster op](#raster-ops) reads.

```sh
curl -fsS -X POST -H "Authorization: Bearer $token" -H "Content-Type: application/json" "$api/raster-values" \
  -d "{\"raster\": {\"asset\": \"$asset_id\"}, \"points\": [[7.61, 46.62], [7.65, 46.6]]}"
curl -fsS -X POST -H "Authorization: Bearer $token" -H "Content-Type: application/json" "$api/raster-statistics" \
  -d "{\"raster\": \"terrain\", \"statistics\": [\"mean\", \"maximum\"], \"polygons\": [{\"type\": \"Polygon\", \"coordinates\": [[[7.6, 46.6], [7.7, 46.6], [7.7, 46.7], [7.6, 46.6]]]}]}"
```

```json
{"bands": [1, 2], "values": [[812.4, 3.0], null]}
{"bands": [1], "polygons": [[{"mean": 1204.7, "maximum": 1893.0}]]}
```

`bands` counts from 1 and leaves the alpha band out. The rows have the order of the request. A point outside the raster is `null`, and so is a band without a value. The statistics are `count`, `mean`, `minimum`, `maximum`, `sum`, `standard_deviation` (of the population), `median` and `most_common`, the lowest of equally common values. A polygon without a value has the count 0 and `null` for the rest.

- A cell belongs to a polygon when its centre is inside. A centre on the edge between two polygons is in one of them. A polygon smaller than a cell can contain no centre. Polygons can overlap, each gets all its cells, and only the part on the raster counts.
- Cells that are not square are read as uploaded. An asset of several files is read on the grid of its finest file, so a cell of a coarser file counts several times.
- Points on `"terrain"` have the height of `/api/v1/elevation/point`. Its statistics are of one height per arc second. Missing height files are downloaded as for a raster op.
- Edges are straight in longitude and latitude, as in GeoJSON.

| Limit of one request | |
|---|---|
| Points | 10,000 |
| Polygons | 1,000 with 200,000 corners together. An outline that crosses the rows of the raster over a million times is refused, and so are polygons that cover over 2 million pieces of rows together |
| Cells times bands | 134 million, 11585 x 11585, counted in whole tiles of the file. Past 1 million cells in one polygon, `median` reads that polygon two more times, or four times when the cells are 32 bit integers or 64 bit |
| Body | 8 MiB |
| Time | 50 seconds |

Past a limit the answer is 413, or 503 for the time, with the reason in `error`: send fewer places. A second request with over 20 points or with polygons answers 429 while another of the same user runs. Four requests with polygons are read at once and the next ones wait for them, inside the 50 seconds. Tables are read in turns of 50 ms on a quarter of the processors. Requests of up to 20 points have another quarter, so a click does not wait for a table.

### Surfaces from points

`POST /api/v1/surfaces` turns measured points into a raster of the values in between. The answer, the job, its limits and the result are those of a raster op with `x-output` `raster`, so the result is an input for the raster ops.

```sh
curl -fsS -X POST -H "Authorization: Bearer $token" -H "Content-Type: application/json" "$api/surfaces" \
  -d '{"points": [[7.61, 46.62, 12.5], [7.63, 46.61, 80.1], [7.62, 46.64, 31.0]], "method": "inverse_distance", "name": "Lead"}'
```

| Field | Meaning |
|---|---|
| `points` | `[longitude, latitude, value]` of each point. Points at the same place are averaged |
| `method` | `kriging`, `kriging_variance`, `inverse_distance` or `spline` |
| `cell_size` | optional, in metres. About 500 cells along the longer side by default, more metres when that takes too long |
| `name` | optional name of the result |

- `kriging` is ordinary kriging from all points. The variogram has 15 lags up to a third of the diagonal of the area, and the spherical or the exponential model that fits them better, by least squares with the pairs over the squared distance as weight. `kriging_variance` is the variance of that estimate, in the square of the value's unit. Both take 10 to 2,000 points.
- `inverse_distance` is the mean of all points with one over the squared distance as weight. `spline` is a regularized spline with tension 40 and smoothing 0.1, as in `v.surf.rst`, and does not pass through the points exactly. Between them it can go below the lowest value or above the highest, so a concentration can come out negative. Both take 3 to 10,000 points.

The surface is computed in the UTM zone at the middle of the points and covers the box around them. In the corners of the box, outside the outermost points, the values are extrapolated.

`summary` in `imagery/tilejson.json` has the band's values and `surface`:

```json
{"method": "kriging", "points": 155, "averaged_points": 0,
 "leave_one_out": {"points": 155, "root_mean_square_error": 0.39, "mean_error": 0.002},
 "variogram": {"model": "spherical", "nugget": 0.05, "sill": 0.64, "range": 900.0,
  "lags": [{"distance": 53.0, "semivariance": 0.12, "pairs": 57}], "line": [[0.0, 0.05]]}}
```

`leave_one_out` estimates each point from the others and compares, in the unit of the values. Kriging keeps the variogram of all points for it. The spline does it for at most 200 points, each from its 300 nearest. `variogram` is `null` for the other methods.

A 400 names the reason: too few or too many points, all values equal, points on one line, on both sides of 180 degrees of longitude, beyond 84 degrees north or 80 south, or over 1000 km apart, or a cell size that would take over a minute, with `finest_cell_size`.

### Satellite images of a period

`POST /api/v1/image-periods` searches an image archive for a place and a period, leaves out clouds, and writes one statistic of an index or band, or the difference of two periods. The result is a private imagery asset like that of a [raster op](#raster-ops): the same tiles, `raster.tif`, tile key and roles, and it is an input for the raster ops. For the area of each class of a burn, run `reclassify` on it.

```sh
curl -fsS "$api/image-periods"
curl -fsS -X POST -H "Authorization: Bearer $token" -H "Content-Type: application/json" "$api/image-periods" \
  -d '{"collection": "sentinel-2", "measure": "nbr", "period": ["2023-09-01", "2023-09-30"],
       "compare_with": ["2023-06-01", "2023-06-30"], "region": [26.0, 40.95, 26.15, 41.05]}'
```

`GET` answers the collections, measures and statistics of this server and needs no token.

| Field | Meaning |
|---|---|
| `collection` | `id` of a collection. A request has no URL |
| `measure` | an index or a band, see below |
| `statistic` | `median` by default, `mean`, `lowest`, `highest`, `latest`, `standard_deviation`, `count`, or `percentile` with `percent` from 0 to 100. The index is computed for each image, then the statistic of each cell. `count` is the number of clear images |
| `period` | first and last day, both included |
| `result` | `period` by default, `trend`, `unusual`, `filled` or `season`, see below |
| `first_year` | for `trend` and `unusual`: the same days of each year from this one on are used |
| `day` | for `filled`: the day to fill, inside `period`, whose other images fill the gaps |
| `compare_with` | with the result `period`: an earlier period. The result is `period` minus `compare_with`, so a burn is below 0 for `nbr` |
| `least_change` | with `compare_with`: the summary has the areas that fell and rose by at least this much. 0.27 for `nbr` by default, none for the others |
| `region` | `[west, south, east, north]` in degrees |
| `cell_size` | in metres, that of the images by default and at least that |
| `most_cloud_percent` | images with more cloud are left out, 60 by default |
| `name` | optional name of the result |

| `result` | Bands | Method |
|---|---|---|
| `period` | the statistic, or its difference | |
| `trend` | 1 change per year where it is significant, 2 change per year, 3 chance of a trend as strong without a real one | One statistic a year. The change is the median of the changes between all pairs of years (Sen 1968). The chance is that of the Mann-Kendall test (Mann 1945, Kendall 1975), exact without equal values, and significant is 0.05 or less. A cell needs a value in 5 years, `first_year` is 4 to 59 years before `period` |
| `unusual` | 1 standard deviations from the mean of the earlier years, 2 difference from it | Peters et al. 2002, with the standard deviation of a sample. A cell needs a value in 5 earlier years |
| `filled` | 1 value on `day`, 2 days to the nearest clear image | Under a cloud the values of the nearest clear image before and after are weighted by days. Without one of them the cell stays empty |
| `season` | 1 start, 2 peak, 3 end, as days of the year of the first day of `period`. They go on after 365 past New Year | For an index, in 90 to 400 days. A median of three images takes out single clouds, then the start and end are at half of the rise and of the fall (White et al. 1997). No date where the index rises by less than 0.1 or the images around it are more than 45 days apart |

- `summary` then has `band_names` and an entry named after the result: the area that fell, rose and has no significant trend, the area more than 2 standard deviations below or above, the area filled, or the area without a season
- Of 100 cells without a real trend about 5 are significant by chance. With 5 earlier years about 14 of 100 ordinary cells are more than 2 standard deviations off, with 10 about 9
- Trends and unusual years are drawn from brown for a fall to green for a rise. The other results are drawn as values. Only the first band is drawn
- Landsat 4 to 7 and Landsat 8 and 9 record slightly different colours, and nothing corrects it. A small trend across 2013 can come from that

| `measure` | Formula | Source |
|---|---|---|
| `ndvi`, vegetation | (nir - red) / (nir + red) | Rouse et al. 1974, NASA SP-351 |
| `evi`, dense vegetation | 2.5 (nir - red) / (nir + 6 red - 7.5 blue + 1) | Huete et al. 2002, Remote Sensing of Environment 83, 195-213 |
| `ndwi`, open water | (green - nir) / (green + nir) | McFeeters 1996, International Journal of Remote Sensing 17, 1425-1432 |
| `nbr`, burned land | (nir - swir2) / (nir + swir2) | Key and Benson 2006, USDA RMRS-GTR-164-CD, which also has the 0.27 |
| `ndmi`, moisture of vegetation | (nir - swir1) / (nir + swir1) | Wilson and Sader 2002, Remote Sensing of Environment 80, 385-396 |
| `ndbi`, built-up land | (swir1 - nir) / (swir1 + nir), the negative of `ndmi` | Zha, Gao and Ni 2003, International Journal of Remote Sensing 24, 583-594 |
| `ground_temperature`, °C | thermal - 273.15 | USGS Landsat Collection 2 Level-2 surface temperature |
| `vv`, `vh`, radar echo in dB | 10 log10(power) | gamma nought corrected for terrain, Small 2011, IEEE Transactions on Geoscience and Remote Sensing 49, 3081-3093 |
| `blue`, `green`, `red`, `nir`, `swir1`, `swir2` | the band, reflectance 0 to 1 | |

| Band | Sentinel-2 | Landsat 8 and 9 | Landsat 4 to 7 |
|---|---|---|---|
| `blue`, `green`, `red` | B02, B03, B04 | 2, 3, 4 | 1, 2, 3 |
| `nir` | B08 | 5 | 4 |
| `swir1`, `swir2` | B11, B12 | 6, 7 | 5, 7 |
| `thermal` | none | 10 | not read |

- Stored numbers become reflectance or Kelvin with the scale and offset of each image's STAC item. earth-search lists the offset of -0.1 also for `sentinel-2-l2a` files whose cells it has already moved by it, those with `earthsearch:boa_offset_applied`. For them the offset is 0. Reflectance below 0 counts as 0, and a cell where an index is outside -1 to 1 has no value
- Cells are clear in Sentinel-2's scene classification 2, 4, 5, 6, 7 and 11 (dark, vegetation, bare, water, unclassified, snow), and in Landsat's `qa_pixel` without the bits for fill, dilated cloud, cirrus, cloud and cloud shadow
- The files that one satellite took within 20 minutes are one image. Of two processings of one tile the newer is read
- The result is in the UTM zone at the middle of the region, on the grid of the images. An image of another zone is resampled onto it
- `summary` in `imagery/tilejson.json` has `bands`, and per period `images`: how many were `found`, `too_cloudy` and `used`, their `days`, `fewest_per_cell`, `most_per_cell` and `square_metres_without_image`. Cells without a clear image, or with none in one of the two periods, have no value

The POST searches the archive and reads the start of one image's files, for 30 seconds at most. The answer is that of a raster op with `download_bytes`, an estimate. The job then downloads the parts of the files that the region needs. While it does, its `progress` goes from 0 to 1, and it takes no memory and no place of another job. At most 3 downloads run at once and one per user, and one ends after 15 minutes. Then the job is `queued` again and is computed as a raster op. The downloaded files are deleted when the job ends, and a restarted server goes on with the files that are missing.

An archive with `filters_by_cql2` is searched once for all years. The others are searched once a year, 3 searches at a time.

A run has at most 4096 x 4096 cells, 60 images per period, 120 for a season, 600 in all, about 1 GiB to download and an estimated minute to compute. On 4 processors that is 14 images of an index of two bands over 4096 x 4096 cells. The refusal of a larger one has `finest_cell_size` when a coarser one fits.

| Answer | When |
|---|---|
| 400 | a field is not accepted, no image is there or all are too cloudy, or the run is too large |
| 401, 403 | as for a raster op, with the same scope `tiletopia:raster-ops` |
| 429 | the archive is being searched for another request of the caller, or 10 of the caller's ops are waiting |
| 503 | the archive could not be used |

`TILETOPIA_IMAGE_COLLECTIONS` names a JSON file that replaces the three built-in collections, and an empty value turns the feature off. The built-in list is [image_collections.json](https://github.com/GeoLang/geoplumb/blob/master/crates/geoplumb-server/src/image_periods/image_collections.json): Sentinel-2 from `earth-search.aws.element84.com` and Landsat and Sentinel-1 radar (`sentinel-1-rtc`, calibrated and set onto the terrain) from `planetarycomputer.microsoft.com`, all without an account. The server sends them the region and the days of a request. An entry needs a STAC API with item search, one COG per band with `raster:bands` scale and offset, and a file that marks clear cells by `values` or by `bits_not_set`. An entry without `clear_cells` has no clouds, and one with `cells_are_values` needs no scale and offset. File URLs have to be https unless the API itself is http, redirects are not followed, and `token` names the service and storage host of an archive that signs its URLs as Planetary Computer does.

### Lidar scans

`POST /api/v1/scan-ops` reads one LAS or LAZ asset of the caller and writes a new private asset. A scan that failed to tile because it has too many points is accepted too, so it can be thinned. The files of a merged upload count as one scan.

```sh
curl -fsS -H "Authorization: Bearer $token" "$api/assets/$scan_id/scan"
curl -fsS -X POST -H "Authorization: Bearer $token" -H "Content-Type: application/json" "$api/scan-ops" \
  -d "{\"input\": \"$scan_id\", \"product\": {\"kind\": \"terrain_model\"}, \"cell_size\": 0.5}"
curl -fsS -H "Authorization: Bearer $token" -o cleaned.laz "$api/assets/$cleaned_id/scan.laz"
```

| `product.kind` | Result | Settings |
|---|---|---|
| `terrain_model` | GeoTIFF with the mean height of the ground points of each cell | `ground`, `largest_gap` |
| `surface_model` | GeoTIFF with the highest point of each cell | `largest_gap` |
| `heights` | GeoTIFF with one statistic of the heights in each cell | `statistic`: `points`, `lowest`, `highest`, `mean`, `standard_deviation` or `{"percentile": 95}`. `above_ground` measures from the terrain model, so `highest` is the height of trees and buildings. `ground`, `largest_gap` |
| `cleaned_scan` | point cloud, tiled as an upload is, and one LAZ file for each file of the scan | `stray_beyond_deviations`, `ground`, `kept_classes`, `spacing`, `colors_from`, each optional |
| `cut_scan` | point cloud, tiled as an upload is, and one LAZ file | `outline`, `keep`, `joined_with`. It takes an outline, other scans, or both |

- `ground` is `{"widest_object": 33, "steepest_slope_percent": 15}`, in metres and percent. They are the settings of the progressive morphological filter (Zhang and others 2003) with cells of 1 m. A building wider than `widest_object` can be taken for ground, and ground steeper than `steepest_slope_percent` can be left out. A raster uses the ground class of the scan when it has one, and the filter otherwise.
- `largest_gap` is 50 m by default, at most 200. Gaps between points up to that width are filled with a surface stretched between their edges. Wider ones and the land around the scan stay without a value.
- `cell_size` is in metres. By default it is at least twice the spacing of the points.
- Points of the classes 7 and 18, and points marked as withheld, are noise and take no part in a raster.
- `stray_beyond_deviations` removes a point when the mean distance to its 8 nearest points is that many standard deviations above the average of the scan. It also removes the points marked as noise.
- `ground` of a cleaned scan replaces the ground class. A point that had it and is not found again gets class 1.
- `spacing` keeps the first point of each cube with sides of that many metres.
- `colors_from` is an imagery asset with 8 bit colors that covers the scan. Points outside of it keep their color.
- The steps run in that order. The other attributes of the points and the scale stay. The output is LAS 1.4.
- `outline` is the `coordinates` of a GeoJSON MultiPolygon in longitude and latitude, with at most 100,000 corners and at most 60 degrees wide and high. Where a ring crosses itself, a place that it goes around twice, like the middle of a five-pointed star drawn in one line, counts as outside. `keep` is `inside`, the default, or `outside`. A point on the line counts as inside, on the line of a hole too, and one in several polygons is written once.
- `joined_with` lists up to 49 other scans. Points come in the order of the scans, and a point that is in two scans stays twice.
- Scans can be joined in one coordinate system, one unit of height and one vertical CRS. When only some of them name a vertical CRS, `notes` in the summary has a warning.
- A cut scan has all attributes of its points. One scan keeps its point format, scale and offset. Scans that differ get the smallest format with the fields of all, and zeros where a scan has no value. They get the finest of their scales, or 10, 100 or more times that when the area is too wide for it, so a coordinate moves by half of that scale at most.
- Extra attributes of joined scans are matched by name. The same name with another type or scale is refused, and so are the same name twice in one scan and GPS times that count from different starts. Extra bytes that no file describes are joined only when all scans have the same number of them.
- Points of class 12, overlap, in the formats 0 to 5 get class 1 and the overlap flag when the result has a format from 6 on.
- Of the header records only the CRS and the description of the extra attributes are kept, and the lowest and highest value in that description stay those of the whole scan. The creation date is left out, and the name of the program that wrote the file becomes Nubis. Scans with waveform packets are refused.
- The LAZ file of a cleaned or cut scan has the CRS of the uploaded files. It gets the CRS typed at the upload when they name none, and WKT when a point format from 6 on has only GeoTIFF keys, which PDAL does not read there. A CRS that cannot be written as WKT 1 is left out, and `notes` says so. A joined scan has a vertical CRS only when the first scan has one.
- `notes` also names the files without colors, whose points are black beside colored ones, and says when the coordinates are rounded to coarser steps than those of the finest scan.
- The LAZ file of a cut scan with too many points for its tiles stays stored: the job fails, and `scan.laz` works.
- Heights are metres in a raster, whatever the unit of the scan. Heights of a scan without a vertical CRS count as the unit of its coordinates.
- A scan in longitude and latitude is refused, and for a raster one without an EPSG code or in Web Mercator.
- A point exactly on the border of two cells counts for the cell to the east and to the north.

Jobs, limits and refusals are those of a [raster op](#raster-ops). A scan op takes one of the same 3 places and counts to the same 10 waiting ones. The tiling of a cleaned or cut scan is queued afterwards as a tiling job with the same `job_id`. The summary of a raster also has `ground`, with the number of ground points and `found_by_the_filter`. The numbers of a cleaned or cut scan are `cleaned` in `GET /api/v1/assets/{id}/scan`.

By default one job has 1 GiB, and with 4 processors a scan of 5000 x 4000 m with 196 million points as LAZ gives a terrain or surface model of 1 m cells in half a minute. The estimate refuses a scan op over 1 minute, so about 200 million points are the most for one reading of a LAZ file. A scan without a ground class is read twice for a terrain model, and `above_ground` and a percentile read it more often. Thinning takes 150 million points. Removing stray points holds every point in memory, 22 bytes each: about 29 million points fit in 1 GiB, and with more memory about 45 million in the minute.

### Raw satellite scenes

A raw scene is an image as the satellite saw it, with RPC numbers that tell where each pixel is at a given height. It is uploaded once, and each of its images can then be set onto the terrain as often as needed.

```sh
curl -fsS -H "Authorization: Bearer $token" -F file=@delivery.zip "$api/scenes"
curl -fsS -X POST -H "Authorization: Bearer $token" -H "Content-Type: application/json" "$api/scenes/$scene_id/orthorectify" \
  -d '{"image": "IMG_PHR1B_MS_002/DIM_PHR1B_MS_1.XML", "name": "Port"}'
```

The upload is one zip of the whole delivery, or the files of one scene in several `file` fields, such as `photo.tif` and `photo.RPB`. It is at most 4 GiB, packed and unpacked. These are read:

- Pleiades, Pleiades Neo and SPOT 6 and 7 in DIMAP 2, by their `DIM_*.XML`, with GeoTIFF or JPEG 2000 tiles. Only sensor products are raw. An `ORTHO` product is on the ground already, so upload its GeoTIFF as an asset.
- WorldView, GeoEye and QuickBird, by their `.TIL` with its `.IMD` and `.RPB` and GeoTIFF tiles. NITF tiles are not read.
- Any GeoTIFF with RPC numbers in its tag, or in an `.RPB`, `_RPC.TXT` or `<isd>` `.XML` beside it.
- Sentinel-1 GRD radar products, by their `manifest.safe`, see [Sentinel-1 radar](#sentinel-1-radar).

The answer has `id`, `deleted_at`, `images`, each with `name`, `columns`, `rows`, `bands`, `cell_size` in metres and `bounds` in degrees, and `unusable`, the images that cannot be used with the reason. An upload with no usable image answers 400. The files are deleted 48 hours after their last use, and results stay. A user has at most 4 uploads and sends one at a time. `GET /api/v1/scenes` lists them and `DELETE /api/v1/scenes/{id}` deletes one. Nobody else sees them, admins neither.

| Field of `orthorectify` | Meaning |
|---|---|
| `image` | `name` of one of the images |
| `terrain` | `"terrain"`, the default, or `{"asset": "<uuid>"}`, a raster with one band |
| `heights_above` | `mean_sea_level` or `wgs84`, for a terrain of your own |
| `metres_per_height_unit` | optional, such as 0.3048 for feet |
| `cell_size` | optional, in metres. The size of a pixel on the ground by default |
| `name` | optional name of the result |

RPC numbers take heights above the ellipsoid, and most terrain is above sea level. The difference is up to 100 m, and it moves the scene by up to half of that. `"terrain"` is taken as above the EGM96 geoid. Your own terrain is taken as its vertical CRS says, then as the `height_reference` of its upload says. When neither is there the request answers 400 until it has `heights_above`. The geoid is added from the grids in `PROJ_DATA`, see [Geoid grids](#geoid-grids), and without the grid no scene is made.

The result is in the UTM zone of the middle of the scene, has the bands and the sample type of the image, and is resampled with a cubic kernel. Radar differs, see below. It covers the ground the image shows at every height its RPC numbers are valid for, so it has an edge without values. Terrain that covers a part of the scene gives that part. A pixel is without a value where every band is 0, unless the file declares another nodata value. `summary` in `imagery/tilejson.json` is `{"kind": "scene", "image", "cell_size", "columns", "rows", "share_of_scene", "polarisations"}`, where `share_of_scene` is the part of the scene's area that the terrain covers and `polarisations` is null without radar. The map shows red, green and blue where the `.IMD` or the DIMAP order has them, each from its 2nd to its 98th percentile.

#### Sentinel-1 radar

The upload is the zip of a `.SAFE` folder, with ESA's file names. IW, EW and stripmap GRD products made by IPF 2.90, of March 2018, or later are read. SLC, raw and ocean products and other satellites answer 400 with the reason. The images are kept in tiles, since ESA stores them in strips of a whole line, which are slow to read in parts.

Each product gives an image of both polarisations and one of each, with `polarisations` in the answer, such as `["VV", "VH"]`, one for each band. `cell_size` is the size of a pixel, 10 m for IW, doubled until the GeoTIFF fits in 4 GiB. Both polarisations of an IW product start at 20 m.

The values are gamma nought in decibels as float32, for ground without slopes, with the thermal noise removed. The ready `sentinel-1-rtc` images are gamma nought too, so the two compare on level ground. Power is resampled with a bilinear kernel, and averaged in the overviews, before the logarithm is taken. A power that the noise removal leaves at 0 or less has no logarithm, so nothing is below -40 dB. Pixels that ESA marks as having no value or no noise estimate are nodata.

- Slopes are not corrected. A slope that faces the radar is bright, a steep one folds over, and one that faces away can lie in shadow. These cells have a value and no mark.
- The orbit is the one in the product, which is within some centimetres of the precise one. The atmosphere and the processor leave an error of about 5 m. The ready images lie 5 m to the west and 12 m to the north of it.
- `"terrain"` has the sea floor under the sea, so a height below sea level is taken as sea level. When the ground points in the product are lower, as at the Dead Sea, the lowest of them is the limit. Land below sea level that they miss, such as a polder, is up to its depth in the wrong place. Your own terrain is used as it is, and there is no value where it has none.
- The map shows VV, VH and VV as red, green and blue, and one polarisation in grey.

#### Limits

A scene runs as a [raster op](#raster-ops) does, with the same answers and limits, except for these:

- The heights of up to 60 square degrees are downloaded for a scene, where an op may have 16.
- One scene is computed at a time on the server, at a lower processor priority. It takes one of the three places of raster ops.
- An estimate over 15 minutes, a side over 65,535 cells or a GeoTIFF that could pass 4 GiB is refused with `finest_cell_size`. One band of 16 bits fits up to 40,000 cells a side, and four up to 20,000. A run is stopped after 45 minutes.

### STAC search and collections

`GET /api/v1/stac/search` forwards an item search to an upstream STAC API and returns its item collection unchanged. It takes `bbox=west,south,east,north` in degrees, `datetime` as a STAC instant or interval, `collections` as a comma-separated list, and `limit`, capped at 500 and 10 by default. `GET /api/v1/stac/collections` returns the upstream's `/collections` unchanged.

- `TILETOPIA_STAC_API`: upstream STAC API root, for example `https://example.org/stac/v1`. Any catalog with an item-search endpoint works.

Unset, both routes answer 503 naming the variable. An upstream that cannot be reached or refuses the call answers 502, and so does a 200 with no `features` or `collections` array. `GET /api/v1/stac` is this server's own catalog root, and with no upstream configured it links to neither route and claims only the core conformance class.

### Terrain sources

The `/api/v1/terrain/` routes read DEM files under `<data-dir>/dem` first and fall back to SRTM tiles downloaded from `https://elevation-tiles-prod.s3.amazonaws.com/skadi`, which `TILETOPIA_SRTM_BASE_URL` overrides. A failed download answers 503 naming the tile. One request fetches only as many SRTM tiles as fit in a third of the 1 GiB task, which is four, and at most two such requests or imagery decodes build at once. A wider terrain tile renders flat from SRTM, as the low zooms always have.

For terrain with no upstream at all, put a prebuilt bundle under `<data-dir>/terrain_bundles/<name>/`: a `layer.json` beside a `{z}/{x}/{y}.terrain` tree, which is what `ctb-tile` writes and what the `terrain_bundle` export produces. `GET /api/v1/terrain/bundles` lists the names, and each one is a terrain source:

```javascript
const terrain = await Cesium.CesiumTerrainProvider.fromUrl(
    'http://localhost:3000/api/v1/terrain/bundles/alps/'
)
viewer.terrainProvider = terrain
```

- The bundle's `layer.json` is served with its `tiles` template made relative, so a bundle built for another host resolves here.
- Tiles gzipped in place go out with `Content-Encoding: gzip`.
- A `layer.json` with no `available` array gets one built from the tile tree, because CesiumJS throws on the first tile without it. That walk touches every tile, so ship `available` in a large bundle.
- Bundles must be `quantized-mesh-1.x`, on `tms` or `slippyMap`, in EPSG:4326 or EPSG:3857. Anything else is refused with the reason in the log.

The tiles of an uploaded DEM are a terrain source too. `GET /v1/assets/{id}/endpoint` answers with `/api/v1/terrain/bundles/{id}/`, which `CesiumTerrainProvider` takes as is. An asset with no tiles gets a 404 naming its status and the route of its jobs.

`GET /api/v1/terrain/bundles` lists the directories under `terrain_bundles` to everyone, and the id of a tiled terrain asset to a caller who may view it. A uuid is always the id of an asset, so a directory named after one is not listed or served.

`POST /api/v1/assets` with a tif, tiff, hgt, dt0, dt1, dt2, asc or img file, or a zip of a flt and its hdr, queues a job, and `POST /api/v1/assets/{id}/tile` rebuilds the bundle with the `crs` of the asset's latest job. When the job is done, the asset's endpoint answers as above.

- The tile tree runs from both root tiles down to the first level as dense as the DEM's coarser axis, at most level 23. Tiles are not gzipped on disk.
- Tiles have vertex normals. They have a water mask too when [global terrain](#global-terrain) is configured, from the same Copernicus water bodies, and a mask that cannot be read fails the job. `layer.json` lists what the bundle has, and a tile goes out with the extensions the client asks for.
- Ground the DEM does not cover is flat at height 0, so a tile straddling the DEM's edge has a step there. A void within 100 samples of a valid sample takes the mean of its nearest filled neighbours, before any reprojection, and the fill is logged with no message on the job. A void farther out is flat at height 0 too. Heights are converted from the vertical CRS the file names, as below, and pass through unchanged when it names none.
- The vertical CRS of a DEM is the one in its GeoKeys, then the one in an EPSG code with heights such as `EPSG:7415`, then the one in the `.prj` beside it, or for an `.img` in its projection record. Its heights are converted to metres above the WGS84 ellipsoid with its unit and its geoid, each file of a merge with its own. EGM96 takes the geoid of `TILETOPIA_GLOBAL_TERRAIN_GEOID_URL` when global terrain is configured. Any other vertical CRS, such as EGM2008 or NAVD88, goes through projicio and needs its geoid grid in a directory listed in `PROJ_DATA`, see [Geoid grids](#geoid-grids). HGT and DTED name no vertical CRS, so their heights pass through.
- A DEM whose vertical CRS cannot be converted fails its job with `dem_vertical_crs_unsupported` and the name of the CRS and of a grid that converts it. That includes a DEM that reaches past the edge of the grid.
- An Ion upload can say what the heights mean, as on Ion. `toMeters` replaces the unit the file names, and is not applied on top of it. `heightReference` replaces the datum the file names, and the file's unit still applies. `MEAN_SEA_LEVEL` adds the geoid of `TILETOPIA_GLOBAL_TERRAIN_GEOID_URL`, EGM96 when that is the suggested grid, and answers 400 when global terrain is not configured. `WGS84` adds none. On `POST /api/v1/assets` the field `height_reference` does the same with `mean_sea_level` and `wgs84`. It also applies to point clouds, where `mean_sea_level` is EGM2008 and needs no global terrain, and it answers 400 on any other file.
- `waterMask` `true` marks the samples at height 0 of the file's own datum as water, within 5 mm, and ground the DEM does not cover, or the base terrain's water there. `false` leaves the mask out. Without the option the mask is the Copernicus one above.
- `baseTerrainId` makes a terrain of the whole Earth with the DEM on top. The DEM's samples are kept as they are. A void, and the ground past the outer samples, is the base terrain, and the two are blended across one DEM sample, so the DEM's edge is as steep as the two differ. `layer.json` has the credits of the base.
- On the global terrain the new bundle has the whole Earth at levels 0 to 4, 682 tiles with vertices 20 km apart, and at each deeper level down to 14 the tiles within two tiles of the DEM. So detail falls off with distance from the DEM, and CesiumJS draws the coarser tile farther out.
- On an uploaded terrain it has every tile of that terrain, as hard links except where the DEM reaches, so it is as deep as the base everywhere. A base of over 100,000 tiles is refused, and so is one that is not in EPSG:4326 with TMS rows.
- HGT takes its location from the file name (`N47E011.hgt`), so keep that name in the upload. DTED takes its location from the file header. A GeoTIFF takes it from its ModelTiepoint or ModelTransformation tags and its GeoKeys, and the upload's `crs` field (an EPSG code) names the CRS for a file with none. The file's own CRS wins over the field. Anything but EPSG:4326 is reprojected through projicio.
- An `.asc`, `.flt` or `.img` takes its CRS from its `.prj` or its own projection record, and from the `crs` field when it has none. Zip an `.asc` with its `.prj` to send both. Each is converted to a GeoTIFF for the job and counts the memory given under [Imagery tiles](#imagery-tiles), against the job's share.
- A refused DEM fails its job with one of these reasons at the start of `error`: `dem_too_large`, `dem_too_small`, `dem_no_elevations`, `dem_not_georeferenced`, `dem_rotated`, `dem_no_crs`, `dem_crs_unsupported`, `dem_bounds_invalid`, `dem_crosses_antimeridian`, `dem_bands`, `dem_vertical_crs_unsupported`. A file the reader cannot parse, such as an HGT with no tile name, fails with the reader's message instead.
- `dem_too_large` is 67,108,864 samples in one file, an 8,192 by 8,192 grid, at 16 bytes per sample in the 1024 MiB one job gets by default. A larger [`TILETOPIA_MEMORY_LIMIT_MIB`](#tiling-jobs) raises it.
- Several DEM files of one Ion upload become one bundle, see [Tiling jobs](#tiling-jobs).
- Deleting the asset deletes its bundle.

### Geoid grids

With `PROJ_DATA` set to a directory of [PROJ's grids](https://cdn.proj.org), `tiletopia serve` and `tiletopia tile` convert heights with the ones they find there. The Docker image sets it to `/opt/tiletopia/geoid-grids`, which has `us_nga_egm08_25.tif` for EGM2008, `us_nga_egm96_15.tif` for EGM96, and for NAVD88 `us_noaa_g2018u0.tif` for the contiguous United States, `us_noaa_g2012ba0.tif` for Alaska and `us_noaa_g2012bh0.tif` for Hawaii. All five are in the public domain. To add grids, mount a directory and set `PROJ_DATA` to both, separated by a colon. A grid is read into memory on first use. This covers DEMs, point clouds, and meshes and IFC files in a compound CRS. Unset, no grid is used. A DEM fails without its grid. The others take their heights as ellipsoidal, and the finished job has the grid to install in `error`, such as `DHHN2016 height at 366100, 5702500 needs the grid de_bkg_gcg2016.tif, which this server does not have`. The place is one point of the upload in its CRS. Tile the asset again after adding the grid.

### Global terrain

`/api/v1/terrain/global/` is quantized-mesh terrain for the whole Earth, generated on request from Copernicus DEM GLO-30 with no Ion account. A tile reads the one-degree Copernicus cells under it over HTTP `Range`: a header read per cell, then one read per run of adjacent internal tiles its window touches, from the coarsest overview still as fine as the tile's sample spacing. Heights are converted from EGM2008 to height above the WGS84 ellipsoid with a geoid grid, since CesiumJS places quantized-mesh heights on the ellipsoid.

- `TILETOPIA_GLOBAL_TERRAIN_DEM_URL`: root of the GLO-30 COGs, `https://copernicus-dem-30m.s3.amazonaws.com` for the AWS Open Data bucket. A cell is read from `<root>/<name>/<name>.tif`, with names like `Copernicus_DSM_COG_10_N46_00_E007_00_DEM`, and its water body mask from `<root>/<name>/AUXFILES/`, in `Copernicus_DSM_COG_10_N46_00_E007_00_WBM.tif`. A mirror needs both files. A cell with heights and no mask answers 503 naming the mask.
- `TILETOPIA_GLOBAL_TERRAIN_GEOID_URL`: a geoid undulation grid covering the globe, as a pixel-is-point COG, read whole into memory on first use. `https://cdn.proj.org/us_nga_egm96_15.tif` is EGM96 at 15 minutes, 1440x721 samples in 2.7 MB. A grid over 2,000,000 samples is refused, which rules out EGM2008 at 2.5 minutes.
- `TILETOPIA_GLOBAL_TERRAIN_COARSE_URL`: optional, the world elevation COG that `tiletopia build-coarse-dem` writes (see [Coarse DEM](#coarse-dem)), as an `http(s)://` URL on a host that answers `Range`, or as `file:///path`. Levels 0 to 6 take their heights and water mask from it, from the coarsest overview still as fine as the tile, and the [bathymetry layer](#global-bathymetry) needs it. Unset, levels 0 to 6 are the geoid surface with no water mask. A file that does not cover the globe, does not have the three bands, has samples with no value or answers 404 makes those tiles answer 503 naming the file.
- `TILETOPIA_GLOBAL_TERRAIN_CACHE_DIR`: where generated tiles are written, as `{source}/{z}/{x}/{y}.terrain`. `{source}` is 16 hex digits of a SHA-256 of the tile version and the DEM, geoid and coarse URLs, so tiles built from other URLs or by an older version are never served. Their directories are not deleted and do not count toward the cap.
- `TILETOPIA_GLOBAL_TERRAIN_CACHE_MB`: size cap of the current `{source}` directory, 1024 by default, and of the bathymetry layer's `{source}-bathymetry` beside it. Past it the oldest tiles are deleted. A value that is not a whole number above 0 refuses startup.
- `TILETOPIA_GLOBAL_TERRAIN_ION_ASSET_ID`: an Ion asset id that resolves to this layer. New assets never take it, and startup is refused, naming the variable and the asset, when an asset already holds it. `Cesium.createWorldTerrainAsync()` asks for id 1 in the CesiumJS 1.147 source, so with `1` this layer answers that request once `Cesium.Ion.defaultServer` points at this server. `GET /v1/assets/{that id}/endpoint` takes no token. A headed CesiumJS 1.147 run over Bern on 2026-11-13 loaded it through `Cesium.Terrain.fromWorldTerrain()`.

- `TILETOPIA_GLOBAL_BATHYMETRY_ION_ASSET_ID`: the same for the bathymetry layer. `Cesium.createWorldBathymetryAsync()` asks for id 2426648 in the CesiumJS 1.148 source.

With the DEM URL, the geoid URL or the cache directory unset, both routes answer 503 naming what is missing. A read that times out, loses its connection or gets a 5xx or 429 is repeated once after half a second. A read that still fails answers 503 naming the file.

```javascript
const terrain = await Cesium.CesiumTerrainProvider.fromUrl(
    'http://localhost:3000/api/v1/terrain/global/',
    { requestVertexNormals: true, requestWaterMask: true }
)
```

- Levels 7 to 14 read the one-degree DEM. Level 14 is the first whose samples are finer than GLO-30's one arc-second, and CesiumJS upsamples past it. Levels 0 to 6 read `TILETOPIA_GLOBAL_TERRAIN_COARSE_URL` when it is set, and otherwise carry the geoid alone. A level 6 tile spans up to 16 one-degree cells and a level 0 tile 32,400, which is why those levels do not open a cell each.
- Ocean has no Copernicus cell, and the [AWS registry entry](https://registry.opendata.aws/copernicus-dem/) says to take its height as 0. The 25 land cells GLO-30 has not released, over Armenia and Azerbaijan, answer 404 too. Both are read from the coarse DEM when it is set, so Yerevan is land at 60 arc-seconds. Without it they are sea level and water.
- Copernicus heights are on EGM2008 and the suggested grid is EGM96, so the difference between the two geoid models stays in the heights.
- One tile build reads at most nine cells, one after another. Counted from its buffers it peaks near 30 MB: the compressed internal tiles of one cell, about 10 MB at full resolution, and one decoded 1024-pixel tile, 16 MB. Fetched bytes are kept in memory up to 96 MiB, so neighbouring tiles share their reads, and the EGM96 grid takes 8 MB. A build takes one of the two slots the SRTM terrain builds share.
- GLO-30 overviews stop at 8 arc-seconds. Levels 7 to 9 step 79 to 20, so a vertex there is the mean of the overview pixels around it.
- Every tile is 65 by 65 vertices. Tiles go out gzip or brotli compressed to a client that accepts it.
- `layer.json` lists `octvertexnormals` and `watermask` under `extensions`. A tile has the ones the client asks for, in `Accept: application/vnd.quantized-mesh;extensions=octvertexnormals-watermask` or in `?extensions=octvertexnormals-watermask`, which is what CesiumJS sends for an Ion asset. The disk cache has both.
- A vertex normal comes from the heights one vertex to each side of it, past the tile edge too, so two tiles of a level have the same normal at a shared vertex. At the poles it is the axis.
- The water mask is 256 by 256 bytes from the north-west corner, 0 for land and 255 for water, or one byte for a tile that is all one of them. It comes from the Copernicus water body mask, which has ocean, lakes and rivers and is part of GLO-30 under the same licence.
- The horizon occlusion point in the tile header is the one the format describes, so CesiumJS draws and refines fewer tiles behind the horizon. A level 0 tile spans half the globe and has none, and its point is NaN.
- There is no metadata extension, since `available` in `layer.json` lists every tile.

GLO-30 is published under the [Copernicus DEM GLO-30 licence](https://dataspace.copernicus.eu/explore-data/data-collections/copernicus-contributing-missions/collections-description/COP-DEM), free, full and open, which allows reproduction, distribution and adaptation. Article 6(b) requires this notice on adapted data, and layer.json `attribution` and the Ion endpoint carry it, with the same notice for WorldDEM-90 when the coarse DEM is set: "produced using Copernicus WorldDEM-30 © DLR e.V. 2010-2014 and © Airbus Defence and Space GmbH 2014-2018 provided under COPERNICUS by the European Union and ESA; all rights reserved". Article 6(c) asks a deployment that serves the data to state in its terms: "The organisations in charge of the Copernicus programme by law or by delegation do not incur any liability for any use of the Copernicus WorldDEM-30". The PROJ EGM96 grid is marked "Derived from work by NGA. Public Domain".

#### Coarse DEM

`tiletopia build-coarse-dem` writes the file for `TILETOPIA_GLOBAL_TERRAIN_COARSE_URL`:

```bash
curl -LO https://www.ngdc.noaa.gov/mgg/global/relief/ETOPO2022/data/60s/60s_surface_elev_gtif/ETOPO_2022_v1_60s_N90W180_surface.tif
tiletopia build-coarse-dem --etopo ETOPO_2022_v1_60s_N90W180_surface.tif --output copernicus-etopo-coarse-60s.tif
```

It is a 21600 by 10800 COG of three 16-bit bands on EGM2008, in metres and percent: the surface, the floor under sea and lakes, and the share of water. The ETOPO download is 466 MB, and the command reads about 5 GB of overviews from the Copernicus GLO-90 bucket.

- The surface and the share of water are Copernicus GLO-90, which has the cells over Armenia and Azerbaijan that GLO-30 does not. Ocean is 0.
- The floor is [ETOPO 2022](https://doi.org/10.25921/fd45-gt74) in pixels that are all sea or all lake, and only where every 15 arc-second source of the pixel is GEBCO, GMRT, BlueTopo, BOEM or a NOAA model, by the source id tiles of ETOPO. No land height of ETOPO is in the file, because most of it is FABDEM, which is [CC BY-NC-SA 4.0](https://data.bris.ac.uk/data/dataset/s5hqmjcdj8yo2ibzi9b4ew3sn).
- Other sea and lake pixels are interpolated from the ETOPO floor beside them and the land, which has a depth of 0, up to three pixels away. They are the shore, and water where ETOPO took FABDEM, Copernicus or Shallow Bathymetry Everywhere, the last of which states no licence. A shore pixel takes the depth times its share of water. Farther from the ETOPO floor, in a lake it has no depths for and in every river, the floor is the water surface.
- The file needs the two credits the layers below carry: the Copernicus GLO-90 notice, and for the floor ETOPO 2022 with GEBCO and [GMRT](https://www.gmrt.org/about/terms_of_use.php), which is CC BY 4.0.

#### Global bathymetry

`/api/v1/terrain/bathymetry/` is the floor band of the coarse DEM: Copernicus GLO-90 land with the ETOPO 2022 sea floor and lake beds in place of the water surface. It has levels 0 to 8, vertex normals and no water mask. Land in it is at 60 arc-seconds, not GLO-30. Without `TILETOPIA_GLOBAL_TERRAIN_COARSE_URL` it answers 503.

### World imagery

`Cesium.createWorldImageryAsync` asks for Ion asset 2, 3 or 4, for its aerial, labelled and road styles, and a `Cesium.Viewer` with no options asks for 2. With these three set, all three ids resolve to one imagery tile URL. Set all of them or none, otherwise startup is refused.

- `TILETOPIA_WORLD_IMAGERY_URL`: web mercator tiles with `{z}`, `{x}` and `{y}`, or `{reverseY}` for rows counted from the south, such as `https://tile.openstreetmap.org/{z}/{x}/{y}.png`. The browser loads the tiles from that server, not through this one, so a key in the URL is public. Check that the provider's terms allow your use.
- `TILETOPIA_WORLD_IMAGERY_ATTRIBUTION`: the credit CesiumJS shows on the map, as HTML, such as `© OpenStreetMap contributors`.
- `TILETOPIA_WORLD_IMAGERY_MAX_ZOOM`: the deepest level the tiles have, 19 for OpenStreetMap.

`GET /v1/assets/{2, 3 or 4}/endpoint` takes no token then. Startup is refused when an asset already has one of these ids, which happens on a server first used before ids started at 5. Give that asset a new id with the server stopped, here for id 2, and change the id in the apps and API keys that use it:

```bash
sqlite3 <data-dir>/tiletopia.db "UPDATE ion_id_counter SET last_ion_id = last_ion_id + 1; UPDATE assets SET ion_id = (SELECT last_ion_id FROM ion_id_counter) WHERE ion_id = 2;"
```

### Global buildings

`/api/v1/buildings/osm/tileset.json` is one 3D Tiles 1.1 tileset of OpenStreetMap buildings, built on request from their footprints. It is an implicit quadtree of 15 levels over a region covering the globe, with `ADD` refinement, so each building is in one tile. A built tile is written to disk as a GLB, and later requests read the disk.

The buildings come from one of two sources. Setting both refuses startup.

- `TILETOPIA_OSM_BUILDINGS_EXTRACT`: an `.osm.pbf` file on this server, such as one from [Geofabrik](https://download.geofabrik.de/) or [BBBike](https://download.bbbike.org/osm/). The tileset covers what the file covers and needs no internet. The first start reads the file and writes `extract/buildings.index` in the cache directory before the server listens. Later starts read the index. A file with another size or modification time is read again, and the tiles built from the old one are deleted.
- `TILETOPIA_OSM_BUILDINGS_OVERPASS_URL`: an Overpass API interpreter, `https://overpass-api.de/api/interpreter` for the public one, for the whole Earth. Each tile is one query, and at most two run at once. The [public instance's usage policy](https://wiki.openstreetmap.org/wiki/Overpass_API) asks for fewer than 10,000 queries a day, so a deployment with real traffic uses an extract or runs its own Overpass.

Both need the cache directory.

- `TILETOPIA_OSM_BUILDINGS_CACHE_DIR`: where built tiles are written, as `{extract or overpass}/{ground}/{level}/{x}/{y}.glb`.
- `TILETOPIA_OSM_BUILDINGS_CACHE_MB`: size cap of the tiles, 1024 by default. Past it the oldest tiles are deleted. The extract's index is not counted. A value that is not a whole number above 0 refuses startup.
- `TILETOPIA_OSM_BUILDINGS_ION_ASSET_ID`: an Ion asset id that resolves to this tileset, with "© OpenStreetMap contributors" in `attributions`. New assets never take it, and startup is refused when an asset already holds it or when it equals `TILETOPIA_GLOBAL_TERRAIN_ION_ASSET_ID`. `Cesium.createOsmBuildingsAsync()` asks for id 96188 in the CesiumJS 1.148 source, so with `96188` this tileset answers that request once `Cesium.Ion.defaultServer` points at this server.

```javascript
Cesium.Ion.defaultServer = 'http://localhost:3000/'
const buildings = await Cesium.createOsmBuildingsAsync()
viewer.scene.primitives.add(buildings)
```

With the source or the cache directory unset, every route answers 503 naming what is missing.

CesiumJS does not request a failed tile again. When Overpass is busy, answers a server error or does not finish a query, the tile's request stays open and the query is sent up to five more times over 67 s. Once Overpass has failed for 60 s in a row, each new request sends one query and answers 503 if it fails, so that waiting tiles do not take all of a browser's connections. Those tiles are missing until the page is reloaded. Nothing is cached for a failed tile.

**Levels.** With an extract, a building is in the coarsest tile whose geometric error is below its size, which is the larger of its footprint's diagonal and its height: over 50 m at level 14, over 100 m at level 13, over 200 m at level 12, and the rest at level 15. Large buildings are drawn from further away that way. With Overpass, only level 15 has content.

**Shapes**

- Closed ways and `type=multipolygon` relations tagged `building` or `building:part`, with their courtyards.
- A building's parts are drawn instead of its outline when they cover at least half of it, and beside it otherwise. A part belongs to the smallest building around it, `type=building` relations are not read.
- `height` in metres or feet, otherwise `building:levels` times 3 m plus the roof, otherwise one level of 3 m, as [Cesium OSM Buildings](https://cesium.com/platform/cesium-ion/content/cesium-osm-buildings/) does it. A part with neither has its building's height. `min_height` or `building:min_level` raises the floor.
- `roof:shape` `flat`, `skillion`, `gabled`, `hipped`, `pyramidal` and `dome`. Other shapes are drawn flat at the full height. So are gabled and hipped roofs on footprints that fill less than 70 % of their rectangle, and pyramids and domes on footprints with a courtyard or a corner hidden from the centre.
- `roof:height` or `roof:levels` sets the roof's height, otherwise it is 3 m or half the building, the smaller. `roof:direction` is the way the slope falls, in degrees or compass points, and `roof:orientation=across` turns a ridge across the long side. `roof:angle` is not read.
- Each building stands on the lowest global terrain height under its corners when [global terrain](#global-terrain) is configured, and on the WGS84 ellipsoid otherwise. The tileset's `extras.ground` names which.

**Properties.** Each building or part is a feature. Styles and picks read these names, which are the ones Cesium OSM Buildings documents:

| Property | Value |
|---|---|
| `elementType`, `elementId` | `way` or `relation`, and the OpenStreetMap id as a number |
| `cesium#estimatedHeight` | the drawn height of the top, in metres, always present |
| `cesium#longitude`, `cesium#latitude` | the building's centre, in degrees |
| `cesium#color` | the building's `building:colour` as a hex colour. Undefined when it has none, or when `roof:colour` is another colour, and then the vertices have both colours |
| `height` | the `height` tag as a number of metres, undefined without one |
| `name`, `building`, `addr:street` and every other tag | the tag's text, undefined on features without it |
| `part#elementId`, `part#height` and so on | the same for the drawn `building:part`, while the names without `part#` describe its building |

A comparison such as `${height} > 50` raises an error in CesiumJS on a feature without a height, so compare `${feature['cesium#estimatedHeight']}`. Names with `#` and `:` are what Cesium's styles use, and the [3D Metadata specification](https://github.com/CesiumGS/3d-tiles/tree/main/specification/Metadata) allows only letters, digits and `_`, so a strict validator reports them.

**Measured** on 2026-12-23 on a 20-core arm64 machine, with [BBBike](https://download.bbbike.org/osm/bbbike/) extracts of 2026-12-19:

| | Toronto | Berlin |
|---|---|---|
| Extract | 103 MB | 184 MB |
| First start, with the index written | 9 to 11 s | 12 to 18 s |
| Memory peak of the first start, file cache included | 2.0 GB | 3.1 GB |
| Index | 67 MB | 95 MB |
| Buildings, libosmium and this server | 739,157 and 739,146 | 1,087,503 and 1,087,476 |
| Building parts, libosmium and this server | 19,973 and 19,974 | 37,119 and 37,119 |
| Largest tile | 5.7 MB | 5.0 MB |

A way that repeats the building tag of the relation it is the outer way of is left out, and libosmium counts it. Memory grows with the number of buildings in the extract, so a country needs a machine sized for it.

### Use with CesiumJS

```javascript
const viewer = new Cesium.Viewer('cesiumContainer')
const tileset = await Cesium.Cesium3DTileset.fromUrl(
    'http://localhost:3000/api/v1/assets/{id}/tileset.json?tile_key={tile_key}'
)
viewer.scene.primitives.add(tileset)
```

### Dashboard

```bash
cd gui
pnpm install
pnpm run dev        # http://localhost:5173, proxies /api to localhost:3000
```

The globe needs no Cesium Ion token and no API key:

| Layer | Source |
|---------|--------|
| Base imagery | OpenStreetMap raster tiles, with Stamen Toner and Esri World Imagery in the layer picker |
| 3D buildings | Overpass API, extruded in the browser |
| Geocoding | [geokode](https://github.com/GeoLang/geokode) at same-origin `/api/geocode/forward`. `pnpm run dev` sends it to this server, which has no such route, so search finds nothing in dev |
| Terrain | this server's `/api/v1/terrain/`, or a flat ellipsoid when it does not answer |
| Photorealistic 3D | Google 3D Tiles, when `VITE_GOOGLE_3D_TILES_KEY` is set |

Log in or create an account from the sidebar. With single sign-on or mailed password links, put the dashboard's address in `TILETOPIA_ACCOUNT_PAGES`, see [Accounts](#accounts). The dashboard keeps the token in `localStorage` and sends it as `Authorization: Bearer` on every call to this server, and as the websocket subprotocol for collaboration. Uploading needs the editor role, which `tiletopia set-role` grants.

`pnpm --dir gui build` writes the dashboard to `gui/dist`. With `TILETOPIA_GUI_DIR` set to that directory, `tiletopia serve` serves it at `/`, and startup is refused when `index.html` or `story.html` is missing there. The Docker image sets it. Another web server works too, as long as `/api` and `/v1` on the same origin reach this server.

- **Assets**: search, and a page per asset with a preview, its name, description and attribution, its jobs, and the CesiumJS code that loads it. Attribution is text with Markdown links, at most 2,000 characters. The asset's Ion endpoint and shared stories send it as escaped HTML
- **Jobs**: the last 50 jobs with progress, errors and a cancel button for an admin, and a user's assets that are not ready for anyone else. An asset's page has its own jobs, with cancel
- **Admin**: users with their role, organization and password links, organizations, storage per user and per asset from `GET /api/v1/admin/storage`, and the last 100 audit rows
- **Account**: password change, connecting single sign-on, and logging out here or everywhere
- **Organization**: members, roles, invitations and settings, linked from the account page
- **Access tokens**: make, change, renew and delete tokens, with requests and bytes per day

The upload form takes every extension of `POST /api/v1/assets`. It asks whether a KML or GeoJSON is tiled or kept as it is, whether a raster is imagery or terrain, and for a longitude, latitude or coordinate system where a file may need one.

Vector tilesets and hosted KML and GeoJSON are draped over the terrain. Voxel assets are drawn with `VoxelPrimitive`, on the asset page and in stories, coloured by the first variable from its least to its greatest value. A slide can choose another variable, range and palette.

### Stories

A story is a list of slides over a globe. An editor writes one under **Stories** in the dashboard, and it is saved 1.2 seconds after the last change. A save names the version it was loaded from in `expected_updated_at`, and answers 409 when the story was changed since.

Each slide has:

- a title and text: headings, paragraphs, lists, bold, italic, links and images
- a camera view, set with **Capture view**
- the assets shown, each in its original colours, one colour, a colour range over a numeric property, or a colour per category. The last two draw a legend
- terrain from `/api/v1/terrain/global` and buildings from `/api/v1/buildings/osm`, both off by default
- text labels at places on the map
- an optional date and time, which turns on sunlight and shadows. With an end time the clock runs from start to end while the slide is shown
- how the camera gets there: fly, fade or cut

Slides are reordered with **Move up** and **Move down** or by dragging. Ctrl+Z undoes and Ctrl+Shift+Z redoes, up to 200 steps, until the page is closed.

`story.html` presents a story. Arrow keys and Page Up/Down change the slide, Home and End go to the first and last, Space plays and pauses, F is full screen. `&play` in the address plays from the start, and `&slide=3` opens slide 3.

**Share** makes a link with a random token and the code of an iframe. The page needs nothing but the token, and the token opens the tiles of the assets on the story's slides and no others. An asset its author may not view stays closed and is left out. Turning sharing off ends the link and the tiles behind it, and sharing again makes a new token. A shared story is also in the list of everyone signed in to the server.

Text is stored as typed blocks and not as HTML, so a story cannot carry a script. Links must be `http`, `https` or `mailto`. Images are PNG, JPEG or WebP up to 5 MB and 8,192 pixels a side, 200 a story, and the editor scales them to 1,600 pixels and drops their EXIF data before sending them. An image on no slide is deleted a day later, at the next upload. The server sends `story.html` with a content security policy that allows scripts from its own origin only, and lets any site frame it. The rest of the dashboard cannot be framed.

---

## Chat agent

The chat agent is not in this repository. [sibyl](https://github.com/GeoLang/sibyl) runs the agent loop against an OpenAI-compatible LLM endpoint, the [GeoLang API](https://github.com/GeoLang/geolang) runs the geospatial tools, and [viewtopia](https://github.com/GeoLang/viewtopia) is the viewer it drives. `scripts/platform-up.sh` in the viewtopia repo starts them together with this server.

---

## Architecture

```
tiletopia/
├── crates/
│   ├── tiletopia-core/       # Octree tiling engine, LOD, .glb writer
│   ├── tiletopia-server/     # Axum REST API, WebSocket, JWT auth
│   ├── tiletopia-ingest/     # Point cloud, DEM and mesh readers
│   ├── tiletopia-capture/    # Out-of-core photogrammetry mesh tiler
│   ├── tiletopia-terrain/    # Quantized mesh terrain generation
│   └── tiletopia-cli/        # tiletopia binary: tile, serve, info, validate, set-role, build-coarse-dem, edge
├── gui/                      # Web dashboard (Vite + CesiumJS)
└── docs/                     # GitHub Pages site
```

`tiletopia edge` prints the cross-build commands for a target and does not run them.

---

## REST API

| Method | Endpoint | Description |
|--------|----------|-------------|
| `GET` | `/api/v1/health` | Health check |
| `POST` | `/api/v1/auth/signup` | Create a viewer account, returns a 24-hour JWT |
| `POST` | `/api/v1/auth/login` | Exchange email and password for a 24-hour JWT |
| `GET` | `/api/v1/users/names?ids={id},{id}` | Display names of up to 100 users, as `{"<id>": "<name>"}` |
| `GET` | `/api/v1/assets` | List the caller's assets |
| `POST` | `/api/v1/assets` | Upload an asset (multipart) |
| `GET` | `/api/v1/assets/{id}` | Asset details |
| `DELETE` | `/api/v1/assets/{id}` | Delete an asset |
| `PATCH` | `/api/v1/assets/{id}` | `{"public": true}` or `false`, who may read its tiles |
| `POST` | `/api/v1/assets/{id}/tile-key` | Replace the asset's tile key |
| `POST` | `/api/v1/assets/{id}/tile` | Start a tiling job. A job's `input_path` is relative to the asset's directory, so a re-tile survives moving the data directory |
| `GET` | `/api/v1/assets/{id}/jobs` | The asset's tiling jobs, newest first |
| `GET` | `/api/v1/jobs/{id}` | One tiling job, used to poll the `job_id` from an upload |
| `POST` | `/api/v1/jobs/{id}/cancel` | Cancel a queued or running tiling job |
| `GET` | `/api/v1/assets/{id}/tileset.json` | Tileset |
| `GET` | `/api/v1/assets/{id}/tiles/{path}` | One tile |
| `GET` | `/api/v1/assets/{id}/imagery/{z}/{x}/{y}.png` | One imagery tile |
| `GET` | `/api/v1/assets/{id}/imagery/tilejson.json` | An imagery asset's TileJSON |
| `GET` | `/api/v1/assets/{id}/imagery/wmts` | WMTS 1.0.0 KVP `GetCapabilities` and `GetTile` |
| `GET` | `/api/v1/assets/{id}/imagery/wmts/1.0.0/WMTSCapabilities.xml` | WMTS 1.0.0 RESTful capabilities |
| `GET` | `/api/v1/assets/{id}/imagery/tms/tilemapresource.xml` | TMS 1.0 TileMap |
| `GET` | `/api/v1/assets/{id}/imagery/tms/{z}/{x}/{y}.png` | One imagery tile, rows from the south |
| `GET` | `/api/v1/assets/{id}/imagery/tms?tile=/{z}/{x}/{y}.png` | The same tile, for a client that appends to the URL |
| `GET` | `/api/v1/assets/{id}/czml` | A CZML asset's document, as uploaded |
| `GET` | `/api/v1/photogrammetry/presets` | Photo set presets, with the ODM options each one sets |
| `GET` | `/api/v1/tilesets` | Built vector tilesets |
| `POST` | `/api/v1/tilesets` | Upload a vector file and queue its build (multipart) |
| `GET` | `/api/v1/tilesets/{id}` | One tileset, with build status and the stderr tail on failure |
| `DELETE` | `/api/v1/tilesets/{id}` | Delete the archive, its row and its martin source |
| `GET` | `/martin/catalog` | Sources the caller may see: operator archives plus their own tilesets |
| `GET` | `/martin/{source}` | TileJSON for a PMTiles source |
| `GET` | `/martin/{source}/{z}/{x}/{y}` | Vector tile from a PMTiles source |
| `GET` | `/api/v1/terrain/layer.json` | Quantized-mesh layer metadata, generated from the DEM |
| `GET` | `/api/v1/terrain/{z}/{x}/{y}.terrain` | Quantized-mesh tile, generated from the DEM |
| `GET` | `/api/v1/terrain/global/layer.json` | Global terrain layer metadata |
| `GET` | `/api/v1/terrain/global/{z}/{x}/{y}.terrain` | Global quantized-mesh tile from Copernicus GLO-30 |
| `GET` | `/api/v1/terrain/bathymetry/layer.json` | Global bathymetry layer metadata |
| `GET` | `/api/v1/terrain/bathymetry/{z}/{x}/{y}.terrain` | Quantized-mesh tile of the sea floor from ETOPO 2022 and land from Copernicus |
| `GET` | `/api/v1/terrain/bundles` | Prebuilt terrain bundles |
| `GET` | `/api/v1/terrain/bundles/{name}/layer.json` | A bundle's layer metadata |
| `GET` | `/api/v1/terrain/bundles/{name}/{z}/{x}/{y}.terrain` | A bundle's quantized-mesh tile |
| `GET` | `/api/v1/terrain/rgb/{z}/{x}/{y}.png` | Terrain-RGB tile for MapLibre |
| `WS` | `/api/v1/realtime/{room}` | Presence, cursors, chat and view sync |
| `GET` | `/api/v1/raster-ops` | The [raster ops](#raster-ops) and their settings |
| `POST` | `/api/v1/raster-ops` | Run a raster op as a job |
| `POST` | `/api/v1/surfaces` | Make a [surface from points](#surfaces-from-points) as a job |
| `GET` | `/api/v1/image-periods` | The satellite image collections, [measures](#satellite-images-of-a-period) and statistics |
| `POST` | `/api/v1/image-periods` | Compute a statistic of the satellite images of a period, the difference of two, a trend, an unusual year, a filled day or a season |
| `POST` | `/api/v1/scan-ops` | Make a raster or another scan from a [lidar scan](#lidar-scans) as a job |
| `POST` | `/api/v1/scenes` | Upload a [raw satellite scene](#raw-satellite-scenes) |
| `GET` | `/api/v1/scenes` | The caller's uploaded scenes |
| `DELETE` | `/api/v1/scenes/{id}` | Delete an uploaded scene |
| `POST` | `/api/v1/scenes/{id}/orthorectify` | Set an image of a scene onto the terrain as a job |
| `GET` | `/api/v1/assets/{id}/raster.tif` | An imagery asset's values as a GeoTIFF |
| `GET` | `/api/v1/assets/{id}/scan.laz` | The scan as LAZ, for its owner |
| `GET` | `/api/v1/assets/{id}/scan` | Size, spacing and CRS of a LAS or LAZ scan |
| `GET` | `/api/v1/audit` | Audit trail, newest first. Instance-admin only |
| `POST` | `/mcp` | [MCP server](#mcp-server) |

Other routes that do real work on request input: STAC search proxies `TILETOPIA_STAC_API`, webhooks deliver signed events, the scheduler runs the jobs it stores, and [access tokens](#access-tokens) authenticate the routes their scopes name. What answers fixed data instead is in [Not implemented](#not-implemented).

### Accounts

A sign-in answers `{"token", "user"}`, a JWT good for 24 hours. Its `sid` claim is the id of a row in the `sessions` table, and every request looks that row up. A refusal has `{"error": "<text>"}`, and a `code` where the table names one.

| Method | Endpoint | Answer |
|---|---|---|
| `GET` | `/api/v1/auth/methods` | `{"password", "signup", "password_reset_email", "single_sign_on": {"name", "start"} or null}`, for the sign-in dialog |
| `POST` | `/api/v1/auth/logout` | 204, ends this session |
| `POST` | `/api/v1/auth/logout-all` | 204, ends every session of the account |
| `POST` | `/api/v1/auth/password/change` | `{"current_password", "new_password"}`. Ends every session and answers a new `{"token", "user"}` |
| `POST` | `/api/v1/auth/password/forgot` | `{"email"}`. 202 whether or not the address has an account. 409 `email_not_configured` without SMTP |
| `POST` | `/api/v1/auth/password/reset` | `{"token", "password"}`. 204, and ends every session. 400 `invalid_link` or `bad_password` |
| `POST` | `/api/v1/admin/users/{id}/password-link` | 201 `{"token", "url", "expires_at"}`, admin only. The link works once within 24 hours |
| `GET` | `/api/v1/auth/sso/start?return_to=&code_challenge=` | Redirects the browser to the provider |
| `POST` | `/api/v1/auth/sso/exchange` | `{"code", "code_verifier"}`. `{"token", "user"}` |
| `POST` | `/api/v1/auth/sso/link` | `{"code", "code_verifier", "password"}` with the account's token. 204, connects the identity to the account |
| `GET` | `/api/v1/users/me` | The account, with `organization` (null, or the organization and the caller's `role` in it), `has_password` and `has_single_sign_on` |

#### Ending sessions

- A token of an ended session is treated as no token: 401 where one is needed. Open websockets of the session are closed with code 4401
- A token whose role is above the account's stored role is refused, so a demotion works on the next request. After a promotion the old token keeps the old role until the next sign-in
- `DELETE /api/v1/admin/users/{id}` also ends the account's sessions, upload credentials, webhooks, scheduled jobs, unfinished exports and the access tokens it created, and deletes its archives. Assets outside an organization stay, visible to admins only. Tokens that other services sign for a deleted account are refused too
- **Other GeoLang services do not look sessions up.** agora, ptolemy, geolang, geokode, itinera and sibyl accept a signed-out token until it expires, up to 24 hours. geolang can still exchange it for a five-minute tool token, which tiletopia accepts unless the account was deleted

#### Password links

`TILETOPIA_SMTP_HOST` turns emailed links on. They work once within an hour. An address gets at most 3 an hour, and one client address may ask 20 times an hour. Set `TILETOPIA_TRUSTED_PROXY_HOPS` behind a proxy, or everybody shares that limit. New passwords have 8 characters or more.

- `TILETOPIA_ACCOUNT_PAGES`: comma-separated URLs of the pages people sign in on. Required with SMTP or single sign-on. Links open the first one, with the token after the `#`: `#password_reset=<token>` and `#invitation=<token>`
- `TILETOPIA_SMTP_HOST`, `TILETOPIA_SMTP_FROM`: the mail server and the sender address
- `TILETOPIA_SMTP_ENCRYPTION`: `starttls` (the default), `tls` or `none`. `TILETOPIA_SMTP_PORT` defaults to 587, 465 or 25 to match
- `TILETOPIA_SMTP_USERNAME`, `TILETOPIA_SMTP_PASSWORD`: optional, set both or neither

#### Single sign-on

OpenID Connect, authorization code flow with PKCE. Register `TILETOPIA_OIDC_REDIRECT_URL` at the provider.

- `TILETOPIA_OIDC_ISSUER`, `TILETOPIA_OIDC_CLIENT_ID`, `TILETOPIA_OIDC_CLIENT_SECRET`: the issuer has to be `https`, or `http` on localhost, and spelled as in its discovery document
- `TILETOPIA_OIDC_REDIRECT_URL`: the address browsers reach `/api/v1/auth/sso/callback` at
- `TILETOPIA_OIDC_NAME`: the button's text. `TILETOPIA_OIDC_SCOPES`: `openid email profile` by default
- `TILETOPIA_OIDC_EMAIL_DOMAINS`: comma-separated. Set, every sign-on needs a verified email of one of them, and password signup refuses them. A subdomain does not match
- `TILETOPIA_OIDC_ROLE_CLAIM` with `TILETOPIA_OIDC_ROLES`: a claim, or a path such as `realm_access.roles`, and a JSON object such as `{"gis-admins": "admin", "gis": "editor"}`. The highest match is stored as the account's role at every sign-on, and no match stores `viewer`
- `TILETOPIA_OIDC_ORG_CLAIM` with `TILETOPIA_OIDC_ORGS`: the same for organizations, `{"surveyors": "<organization uuid>"}`. Losing the claim value takes the account out of a listed organization, unless it is the last owner
- `TILETOPIA_SSO_ONLY=true`: password sign-in, signup and password links answer 403 `sso_only`, password sessions end, and platform tokens signed by other services are refused. geolang's tool tokens still work

The claims are read from the ID token. The userinfo endpoint is not called.

The page makes a random verifier, keeps it in `sessionStorage`, and sends the browser to `start` with its own URL as `return_to` and the base64url SHA-256 of the verifier as `code_challenge`. The browser comes back to the page with `#sso_code=<code>`, good once for one minute at `exchange`, or `#sso_error=` with `access_denied` or `provider_error`.

An identity is the provider's issuer and `sub`, never the email. At its first sign-on:

- No account has its email: an account is created, if the provider says `"email_verified": true`. Otherwise 403 `email_not_verified`
- An account has its email: 409 `account_exists`. The user signs in with the password and connects the identity through `link`
- An account has its email, and its password cannot be used because of `TILETOPIA_SSO_ONLY` or its organization: a verified email takes the account over. The password is deleted, and the account's sessions, access tokens, upload credentials, webhooks, scheduled jobs and unfinished exports end
- The account with its email is connected to another identity: 409 `account_linked_elsewhere`

Deleting an account here does not stop its owner from signing on again as a new viewer. Remove them at the provider too.

#### Organizations

An admin creates one with `POST /api/v1/orgs` and places its first owner with `PUT /api/v1/admin/users/{id}/org`, `{"org_id", "org_role": "owner"}`. An account is in one organization at a time. The organization role is `owner` or `member`, separate from the server role.

| Method | Endpoint | Who |
|---|---|---|
| `GET` | `/api/v1/orgs/{id}`, `/api/v1/orgs/{id}/members` | members. Anyone else gets a 404 |
| `PATCH` | `/api/v1/orgs/{id}` with `name`, `sso_required` | owners |
| `PUT` | `/api/v1/orgs/{id}/members/{user_id}/role` with `role` | owners. 409 `last_owner` for the last one |
| `DELETE` | `/api/v1/orgs/{id}/members/{user_id}?transfer_to=` | owners, or the member who leaves. 409 `last_owner` when the last owner leaves |
| `GET`, `POST` | `/api/v1/orgs/{id}/invitations`, `POST` with `role` | owners. The answer has the link once |
| `DELETE` | `/api/v1/orgs/{id}/invitations/{invitation_id}` | owners |
| `POST` | `/api/v1/orgs/invitations/preview`, `/accept` with `token` | any signed-in account. 400 `invalid_link`, 409 `already_in_an_organization`, 403 `sso_required` |

Server admins may do what owners do. An invitation works once within 7 days, and stops working when its maker is no longer an owner.

Assets and vector tilesets uploaded while a member stay with the organization: when the member leaves or is removed, they go to `transfer_to`, or to the owner who removed them, or to the oldest owner when a member leaves. What the member uploaded before joining stays theirs. Tile keys do not change, so a link the member copied keeps working until `POST /api/v1/assets/{id}/tile-key`. Members do not see each other's assets.

With `sso_required` a member's password sign-in answers 403 `sso_required` and password sessions end.

### Access

An asset is private when it is created, and has a random 128 bit key in `tile_key`. A read of its tile data passes with any one of these, and otherwise answers the 404 a missing asset gets:

- `?tile_key=<key>` on the URL, for a map library that cannot send a header with each tile
- `Authorization: Bearer <jwt>` of the owner or an admin
- An [access token](#access-tokens) with `assets:read` that covers the asset. A token that is unknown, expired or used from a page it does not allow answers as on every other route

`GET /api/v1/assets` and `GET /api/v1/assets/{id}` give the key to the owner and admins. `POST /api/v1/assets/{id}/tile-key` replaces it, and every link with the old one answers 404. `PATCH /api/v1/assets/{id}` with `{"public": true}` lets anyone read the tiles, and the elements of an IFC, and `{"public": false}` ends that.

These are all the `GET` routes that take no token:

| Route | Rule |
|---|---|
| `/api/v1/assets/{id}/tileset.json`, `/tiles/{path}`, `/data/{path}` | the asset's key, or its owner |
| `/api/v1/assets/{id}/ifc-pieces/...`, `/mesh-batches/...` | the asset's key, or its owner |
| `/api/v1/assets/{id}/imagery/...`: XYZ tiles, TileJSON, WMTS and TMS | the asset's key, or its owner |
| `/api/v1/assets/{id}/czml` | the asset's key, or its owner |
| `/v1/assets/{id}/elements`, `/elements/...`, `/tree/children`, `/tree/parents` | the asset's key, or its owner. A story's token does not open them. Without either, 401 |
| `/api/v1/terrain/bundles/{name}/...`, where the name is a uuid | the asset's key, or its owner |
| `/martin/{source}` and its tiles, for a tileset from `POST /api/v1/tilesets` | the key in the tile URL of its TileJSON, or its owner |
| `/api/v1/terrain/bundles/{name}/...`, any other name | anyone |
| `/api/v1/terrain/bundles` | anyone. No token lists the bundles not named after an asset |
| `/api/v1/terrain/layer.json`, `/{z}/{x}/{y}`, `/rgb/...`, `/global/...`, `/bathymetry/...` | anyone |
| `/api/v1/buildings/osm/tileset.json`, `/subtrees/...`, `/content/...` | anyone |
| `/v1/assets/{id}/endpoint` for world terrain, imagery and buildings | anyone, for the ids below and no other |
| `/api/v1/health` | anyone |
| `/api/v1/stories/share/{token}`, `/images/{image_id}` | whoever has the story's token |
| the tile routes of an asset on a slide of a shared story | the story's token as `tile_key`, while the story is shared and its author may view the asset |

"Its owner" includes admins and, for an asset, an access token that covers it.

Every document of a private asset has the key in its links: `tileset.json` and child tilesets, TileJSON, WMTS capabilities, the TMS TileMap, a bundle's `layer.json`, and the URL that `/v1/assets/{id}/endpoint` answers. An access token gets documents without the key, because the key keeps working after the token ends. CesiumJS also copies the query of a tileset or terrain URL to the tiles under it (`Resource.getDerivedResource`), and MapLibre uses the tile URLs of a TileJSON as they are written (`loadTileJson`). GDAL and other TMS clients append `/{x}/{y}.png` to the TileMap's `href`, so for a private asset that is `imagery/tms?tile_key=...&tile=/{z}`. The links inside an uploaded CZML document are served as uploaded.

Imagery and terrain tiles of an asset answer `Cache-Control: private` and everything else of it answers `no-store`, public assets included, so a shared cache keeps none of it. A browser that already loaded an imagery or terrain tile can show it for up to a day after the key is replaced.

The key is a secret in a URL. The audit trail records paths without their query, and a proxy in front of the server has to leave the query out of its log. ViewTopia's nginx config does.

More routes that take no token:

- `/api/v1/auth/signup`, `/login`, `/methods`, `/password/forgot`, `/password/reset`, `/sso/start`, `/sso/callback` and `/sso/exchange`, see [Accounts](#accounts)
- `GET /v1/assets/{id}/endpoint` for the ids in `TILETOPIA_GLOBAL_TERRAIN_ION_ASSET_ID`, `TILETOPIA_GLOBAL_BATHYMETRY_ION_ASSET_ID` and `TILETOPIA_OSM_BUILDINGS_ION_ASSET_ID`, for 2, 3 and 4 when [World imagery](#world-imagery) is set, and no other id

`/tiletopia_ion_uploads/...` takes no JWT. Its requests are signed with the credentials `POST /v1/assets` issued, and those credentials write only under their own asset's prefix.

Everything else needs `Authorization: Bearer <jwt>`, and writes need the editor or admin role. Some routes take an [access token](#access-tokens) instead.

The `role` claim must be exactly `admin`, `editor` or `viewer`. Any other value is refused, so a token from a service with its own role names gets no access here.

On top of the role tier:

| Route | Rule |
|---|---|
| `DELETE /api/v1/assets/{id}`, `POST /api/v1/assets/{id}/tile` | editor and owner of the asset, or admin |
| `PATCH /api/v1/assets/{id}`, `POST /api/v1/assets/{id}/tile-key` | editor and owner of the asset, or admin. Anyone else gets the 404 a missing asset gets |
| `POST /api/v1/raster-ops` | editor and owner of the input asset, or admin. Anyone else gets the 404 a missing asset gets |
| `GET /api/v1/raster-ops` | any platform or tool token |
| `POST /api/v1/surfaces` | editor |
| `POST /api/v1/image-periods` | editor or admin |
| `GET /api/v1/image-periods` | anyone |
| `POST /api/v1/scenes` | editor |
| `GET /api/v1/scenes` | any platform token, for its own scenes |
| `DELETE /api/v1/scenes/{id}`, `POST /api/v1/scenes/{id}/orthorectify` | editor and owner of the scene. Anyone else gets the 404 a missing scene gets, and so does a terrain that is not the caller's |
| `GET /api/v1/assets/{id}/documents/{path}` of a raster op's result | owner of the asset, or admin, or the asset's key. Anyone else gets the 404 a missing asset gets |
| `GET /api/v1/assets/{id}/raster.tif` | owner of the asset, or admin. The asset's key does not open it, and anyone else gets the 404 a missing asset gets |
| `POST /v1/assets/{id}/uploadComplete` | editor and owner of the asset, or admin. Anyone else gets the 404 a missing asset gets |
| `POST /api/v1/scheduler/jobs` with `retile_asset` | editor and owner of the asset, or admin, otherwise 404. The run checks again when it fires, against the creator's stored role, and fails if the check no longer passes |
| webhook deliveries | an event goes only to subscriptions whose creator may view the asset, by the asset's owner when the event is emitted and the creator's stored role. An event for an asset whose row is gone goes to admins only |
| `POST`/`DELETE /api/v1/assets/{id}/annotations` | editor and owner of the asset, or admin. Deletes are scoped to the asset in the path. These serve the `gui/` dashboard. Viewtopia keeps annotations in Agora's live documents |
| `POST /v1/assets/{id}/bcf/import`, `PUT`/`DELETE /v1/assets/{id}/bcf/topics/{guid}`, `POST /v1/assets/{id}/bcf/topics/{guid}/documents`, `DELETE /v1/assets/{id}/bcf/topics/{guid}/documents/{documentGuid}`, `PUT`/`DELETE /v1/assets/{id}/groupings/{groupingId}`, `PUT /v1/assets/{id}/carbon-factors`, `PUT`/`DELETE /v1/assets/{id}/schedule`, `PUT /v1/assets/{id}/schedule/links`, every write under `/v1/assets/{id}/clash-tests`, `POST /v1/assets/compare`, `POST /v1/assets/{id}/ids` | editor and owner of the asset, or admin. Another owner's asset answers 404, as on the reads |
| `PUT`/`DELETE /api/v1/combined-models/{id}/groupings/{groupingId}`, `PUT`/`DELETE /api/v1/combined-models/{id}/schedule`, `PUT /api/v1/combined-models/{id}/schedule/links` | editor and owner of the combined model, or admin. Anyone else gets a 404 |
| `PUT`/`DELETE /api/v1/combined-models/{id}` | editor and owner of the combined model, or admin. `PUT` also needs a view of every model it lists. Anyone else gets a 404 |
| `GET /api/v1/users/names` | any valid platform token, or a tool token with `tiletopia:read`. An agora share link session and an access token are refused. Ids match exactly, and an unknown id is left out. So is a user whose name has an `@` in it or is the account's email, because signup accepts any text as a name |
| `/v2/tokens`, `/api/v1/token-usage` | your own tokens. An admin login also lists every account's with `?allAccounts=true`, and reads and deletes them by id. Anyone else gets the 404 a missing token gets |
| `/v1/labels` | your own labels |
| `PATCH`/`DELETE /v1/assets/{id}`, `PUT`/`DELETE /v1/assets/{id}/labels` | editor and owner of the asset, or admin. Anyone else gets the 404 a missing asset gets |
| `GET /api/v1/assets`, `GET /v1/assets` | token required. Lists your own assets, admins see all |
| `GET /api/v1/assets/{id}`, `/jobs`, `/annotations`, `GET /v1/assets/{id}`, `/endpoint`, `GET /api/v1/jobs/{id}` | owner of the asset, or admin. Anyone else gets the 404 a missing asset gets |
| `POST /api/v1/exports` | editor and owner of the asset, or admin |
| `DELETE /api/v1/exports/{id}` | editor who started the export |
| `GET /api/v1/storage` | any platform token, for its own account |
| `GET /api/v1/terrain/bundles` | no token lists the bundles not named after an asset id. A token adds the bundles of assets you may view, and a bad token answers 401 |
| `POST /api/v1/tilesets` | editor or admin |
| `GET /api/v1/tilesets/{id}` | owner of the tileset, or admin. Anyone else gets the 404 a missing tileset gets |
| `DELETE /api/v1/tilesets/{id}`, `GET /api/v1/tilesets` | owner of the tileset, or admin |
| `POST /api/v1/stories` | editor or admin, and the story records the caller as its author |
| `PUT`/`DELETE /api/v1/stories/{id}`, `POST /api/v1/stories/{id}/images` | editor and author of the story, or admin |
| `GET /api/v1/stories/{id}/presentation`, `/images/{image_id}` | as `GET /api/v1/stories/{id}`. The presentation lists the assets the caller may view |
| `PATCH /v1/assets/{id}` | editor and owner of the asset, or admin. Anyone else gets the 404 a missing asset gets |
| `GET /api/v1/admin/storage` | admin |
| `GET /api/v1/stories`, `GET /api/v1/stories/{id}` | a public story with any valid token, a private one for its author or an admin. Anyone else gets a 404 |

Assets created before ownership existed have no owner, and only admins can read or modify them. To give one an owner, set `owner_id` on its row in SQLite. `/martin` serves the archives from `TILETOPIA_PMTILES_DIR` to any signed-in caller, and a built tileset to its owner, admins and anyone with its key. Another caller gets the 404 a missing source gets. Deleting the tileset is the only way to end its key. `/martin/catalog` lists the archives plus the caller's own tilesets, and admins see every source.

#### Access tokens

Any account makes its own tokens. The value is in the answer that makes or regenerates it and nowhere else, the server stores its SHA-256:

```bash
curl -X POST https://tiles.example.com/v2/tokens \
  -H "Authorization: Bearer $LOGIN_JWT" -H 'Content-Type: application/json' \
  -d '{"name": "city map", "scopes": ["assets:read", "geocode"], "assetIds": [12, 15], "allowedUrls": ["https://example.com"]}'
```

| Route | Does |
|---|---|
| `GET /v2/tokens` | Lists your tokens, with `limit`, `page`, `search`, `sortBy` (`NAME`, `LAST_USED`) and `sortOrder` |
| `POST /v2/tokens` | Makes one. An invalid request answers 409, as Ion's API description says |
| `GET /v2/tokens/{id}`, `GET /v2/tokens/default` | One token |
| `PATCH /v2/tokens/{id}` | Changes `name`, `scopes`, `assetIds`, `allowedUrls`, `expiration` or `tier`. A changed `assetIds`, `allowedUrls` or `expiration`, or `regenerate: true`, answers a new value and stops the old one |
| `DELETE /v2/tokens/{id}` | Ends one |
| `GET /api/v1/token-usage?days=30&tokenId=` | Requests and response body bytes per token and UTC day |

| Scope | Opens |
|---|---|
| `assets:list`, `assets:limited-list` | `GET /v1/assets`. The limited scope lists only the assets in `assetIds` |
| `assets:read` | `GET` on `/v1/assets/{id}`, `/endpoint`, `/elements`, `/ecef` and `/tree`, `POST` on an element's `/snap`, and the asset's tiles |
| `assets:write` | `POST /v1/assets`, `/v1/assets/clipping-polygon`, `uploadComplete`, `PATCH`, `DELETE` and labels on an asset |
| `labels:read`, `labels:write` | `/v1/labels` |
| `profile:read` | the profile fields of `/v1/me` |
| `tokens:read`, `tokens:write` | `/v2/tokens` and `/api/v1/token-usage` |
| `archives:read`, `archives:write` | `/v1/archives` and `/v1/assets/{id}/archives`, downloads with the read scope |
| `exports:read`, `exports:write` | `/v1/assets/{id}/exports` |
| `geocode` | `/v1/geocode/...` and `/v1/coordinate-reference-system` |
| `catalog:read` | `/api/v1/catalog` and `/stac` |
| `elevation:read` | `/api/v1/elevation` |

The last two are this server's and not Ion's. No scope opens an admin route.

- A token does what its account may do at the time of the request. When the account loses the editor role its `assets:write` stops, and when the account is removed its tokens answer 401
- `assetIds` limits every asset route and the tiles. Without it a token covers the assets its account owns, not every asset an admin may see. A token with `assetIds` creates no assets
- `allowedUrls` is compared with the `Referer`, as [Ion does](https://cesium.com/learn/ion/cesium-ion-access-tokens/): protocol and port must match, a domain covers its subdomains, and a URL with a path covers that path and below it on that domain. A request with no `Referer` answers 403. Browsers send another origin only the page's origin unless the page sets `Referrer-Policy: no-referrer-when-downgrade`, so a URL with a path needs that policy. Programs other than browsers can send any `Referer`
- A token with `tokens:write` makes and regenerates only tokens within its own scopes, `assetIds`, `allowedUrls` and `expiration`
- Every account has a default token with `assets:read` and `geocode`. It can be regenerated, which is how to get its value, and nothing else about it changes
- `X-Api-Key` takes a token on every route a scope opens. `access_token` is read only for `assets:read`, the asset list scopes and `geocode`, and not when the request has an `Authorization` header. A login JWT in `access_token` answers 401
- `tier` is `free` (10 requests a second, 10,000 a day), `pro` (100 and 500,000, the default) or `enterprise` (1,000 and no daily limit), counted for all visitors of a page together. Tile requests are counted in the usage and not against the tier
- The endpoint answers a token caller its own token as `accessToken`, which CesiumJS sends with each tile. In the imagery template the token is in the URL
- Usage is written every 10 seconds and kept for 400 days. A stop loses at most the last 10 seconds. A deleted token's usage goes with it
- `/v2/tokens` needs an account stored on this server. A login from another service and a tool token answer 403

The realtime websocket needs any valid JWT. Browsers cannot set the Authorization header on a websocket handshake, so the token goes in as a subprotocol:

```js
new WebSocket(`ws://host/api/v1/realtime/${room}`, ["bearer", jwt])
```

That sends `Sec-WebSocket-Protocol: bearer, <jwt>`, marker first. The 101 response echoes `Sec-WebSocket-Protocol: bearer`, never the token. Non-browser clients can send `Authorization: Bearer <jwt>` instead. A token in the query string is not read here.

The server sets `user_id` on every collaboration message to the sender's JWT `sub` before rebroadcasting it. `user_name` stays client-chosen.

---

## TileTopia vs Cesium Ion

| Capability | TileTopia | Cesium Ion |
|------------|-----------|------------|
| Point cloud, mesh and CAD inputs | LAS, LAZ, E57, PLY, glTF, GLB, OBJ, FBX, DAE, DXF, DWG, CityGML, IFC, LandXML | LAS, LAZ, PLY, glTF, GLB, OBJ, FBX, DAE, CityGML, IFC, RVT, DWG, DXF, DGN |
| Vector inputs | GeoJSON, TopoJSON, GeoPackage, KML, KMZ, Shapefile, file geodatabase, as vector 3D Tiles with attributes. KML, CZML and GeoJSON hosted as uploaded | GeoJSON, TopoJSON, KML, KMZ, Shapefile, geodatabase. KML, CZML and GeoJSON can be hosted as uploaded |
| Raster and terrain inputs | GeoTIFF, COG, JPEG, PNG and JPEG 2000 as imagery. GeoTIFF, DTED, HGT and USGS DEM as terrain. Erdas Imagine, Arc/Info ASCII grid and FLT as either | GeoTIFF, JPEG, PNG, Erdas Imagine, Arc/Info ASCII grid, FLT, DTED, USGS DEM, terraindb |
| Several files in one asset | Point clouds, meshes, rasters, DEMs, and vector files of any formats. Not IFC | Merged into one asset |
| Large photogrammetry meshes | OBJ, glTF and GLB tiled out of core, many files and textures in one asset, up to a 4 GiB upload | Reality Tiler, out of core |
| NetCDF voxels | A grid with levels of height, depth, or pressure with geopotential. One time step an asset, up to 8 variables | Tiled to 3D Tiles |
| Gaussian splats | PLY, compressed PLY and SPZ upload, tiled to SPZ glTF with merged coarser levels | PLY upload through the REST API, and splats reconstructed from photos as a tech preview, tiled to SPZ glTF, with LODs for reconstructed ones |
| Snapping | To the edges, arcs and faces of an IFC element, through CesiumJS's experimental `IonSnapService`, see [Snapping](#snapping) | The experimental route `IonSnapService` calls |
| Outputs | 3D Tiles 1.1, quantized-mesh, terrain-RGB, imagery PNG tiles as XYZ, TMS and WMTS, PMTiles vector tiles with the `martin` feature | 3D Tiles 1.x, and 2.0 as a tech preview, TMS and WMTS, quantized-mesh, GLB |
| Tiling options | Position with height, input CRS as code, WKT or PROJ string, clamping of CityGML and KML models to a terrain, a DEM on top of a base terrain, sea level heights, a water mask from the DEM, DEM heights converted from the vertical CRS in the file, with geoid grids for EGM2008, EGM96 and NAVD88 | The same, and simplification of vector features |
| Tile compression | meshopt, Draco or quantization on mesh geometry, KTX2 on mesh textures, meshopt on point clouds | Includes Draco, meshopt, KTX2 |
| Accounts | Organizations with owners, members and invitation links, OpenID Connect sign-on. Members do not share assets. No SAML | Teams with owners and members. SAML when self-hosted |
| Stories | Editor in the dashboard, slides with text, images, styles, labels and time, shared by link or iframe | Stories |
| Access tokens | Ion's token API: scopes, chosen assets, allowed URLs, expiration and regeneration. Values are shown once | Scopes, chosen assets and allowed URLs, managed through the token API |
| Copies of an asset | Zip archive, export to an S3 bucket, or a zip with an offline viewer. Clips by rectangle or polygon, as 3D Tiles or GLB. Splats clip to 3D Tiles only, global buildings do not clip | Zip archive, export to your S3 bucket or Azure storage, clips by rectangle as 3D Tiles or GLB |
| Uploads from cloud storage | Amazon S3 and other S3 services | Amazon S3, Azure and Sketchfab |
| MCP server | At `/mcp` with 23 tools, with a login or an access token. No OAuth sign-in | Hosted, since 2026-10-12, with OAuth sign-in |
| Self-hosting | AGPL-3.0 binary or Docker image | Cesium ion Self-Hosted on Kubernetes, sold through Cesium's sales team |
| Presence, cursors, chat | WebSocket relay | Not found in Ion's docs |
| Global base terrain | Copernicus GLO-30 quantized-mesh generated on request, levels 0 to 14, with vertex normals and a water mask. Levels 0 to 6 need the file `tiletopia build-coarse-dem` writes, and are the geoid surface without it. The sea floor from ETOPO 2022 at 60 arc-seconds, levels 0 to 8. No Moon or Mars | Cesium World Terrain, the asset `createWorldTerrainAsync` loads, and World Bathymetry, Moon and Mars |
| Global buildings | OpenStreetMap buildings with parts, courtyards, six roof shapes, colours and Cesium OSM Buildings' property names, from a local `.osm.pbf` or an Overpass server. Coarser levels need the `.osm.pbf` | Cesium OSM Buildings, the asset `createOsmBuildingsAsync` loads |
| Global imagery and city models | One imagery tile URL you configure, see [World imagery](#world-imagery) | Bing Maps until June 2028 at the latest, Google Maps, Sentinel-2, Google Photorealistic 3D Tiles, Vexcel 3D Cities |

TileTopia is one AGPL binary you run. The Cesium Ion column was read on 2026-12-23 from [tiler data formats](https://cesium.com/learn/3d-tiling/tiler-data-formats/), [content](https://cesium.com/platform/cesium-ion/content/), [access tokens](https://cesium.com/learn/ion/cesium-ion-access-tokens/), [archives and exports](https://cesium.com/learn/ion/cesium-ion-archives-and-exports/), [Self-Hosted](https://cesium.com/platform/cesium-ion/cesium-ion-self-hosted/) and the [December release post](https://cesium.com/blog/2026/12/04/cesium-releases-in-december-2026/). The accounts row was read on the same day from [ion teams](https://cesium.com/learn/ion/ion-teams/). The compression and presence rows were read on 2026-11-04. No output of this server has been compared with an asset Ion tiled. The Gaussian splats row was read on 2026-11-05 from [3D reconstruction](https://cesium.com/learn/reality-data/reconstruction/), the [forum answer on PLY uploads](https://community.cesium.com/t/converting-3dgs-ply-to-3d-tiles-via-cesium-ion-rest-api/42003/2) and the tiles in CesiumJS's own `Specs/Data/Cesium3DTiles/GaussianSplats`, which ion wrote.

---

## Tests

```bash
cargo test
cd gui && pnpm run test:all   # vitest unit tests, then Playwright e2e
```

The IDS check sidecar has its own tests: run `uv sync --locked` in `sidecars/ids-check`, then `uv run pytest` there.

Feature-gated tests need their feature, for example `cargo test -p tiletopia-server --features martin`.

`scripts/validate-tiles.sh none` uploads a point cloud, a textured GLB and an IFC to a local server, then runs [3d-tiles-validator](https://github.com/CesiumGS/3d-tiles-validator) on each tileset and exits non-zero on any error. With `none` it also downloads the IFC's `/v1/assets/{id}/dxf` export and runs `scripts/check_dxf.py` on it. It needs cargo, node 22, pnpm, curl, jq, openssl and uv. To check another compression value, add it to the `validate-tiles` matrix in `.github/workflows/ci.yml`: the script sends it as the upload's `mesh_compression` field and, for any value except `none`, requires a glTF compression extension in every GLB tile.

`uv run --with ezdxf==1.4.5 scripts/check_dxf.py <drawing.dxf>` loads a DXF, such as a `/v1/assets/{id}/dxf` export, with ezdxf's `recover.readfile`, runs `audit()` on it, and exits non-zero on any error and on any flaw repaired during the load or the audit.

---

## License

AGPL-3.0-or-later, see [LICENSE](../LICENSE).

Copyright (C) 2026 Grok Image Compression Inc.
